use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc;
use futures::future::{Either, select};

use super::*;
use crate::{preview_provider as provider, preview_trace};
use crate::settings::Settings;
use provider::{Frames, Update};

const FIRST: Duration = Duration::from_secs(8);
const UPGRADE: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Source {
    tab: EntityId,
    epoch: u64,
    animated: bool,
}

impl Source {
    fn for_pane(tab: Option<EntityId>, settings: &Settings, covered: bool, active: bool) -> Option<Self> {
        let tab = tab.filter(|_| settings.gridthumb_preview && !covered)?;
        Some(Self { tab, epoch: provider::epoch(), animated: settings.gridthumb_animated && active })
    }
}

pub(super) struct GridPreview {
    pane: u64,
    seq: u64,
    attempted_source: Option<Source>,
    still: Option<Rc<Picture>>,
    stage: Stage,
    held: Option<Held>,
}

struct Held {
    source: Source,
    picture: Rc<Picture>,
}

enum Stage {
    Idle,
    Loading { _request: Request },
    Playing(Rc<Picture>),
}

struct Request {
    cancelled: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Request {
    fn drop(&mut self) {
        // Dropping the GPUI task alone cannot stop a blocking RPC already running on another thread.
        self.cancelled.store(true, Ordering::Release);
    }
}

struct Picture {
    frames: Frames,
    started: Cell<Option<Instant>>,
    last_frame: Cell<usize>,
    changed: Cell<bool>,
    looped: Cell<bool>,
    tick: Cell<Option<Task<()>>>,
    deadline: Option<Instant>,
}

impl Picture {
    fn new(frames: Frames, deadline: Option<Instant>) -> Rc<Self> {
        Rc::new(Self { frames, last_frame: Cell::new(0), started: Cell::new(None), changed: Cell::new(false), looped: Cell::new(false), tick: Cell::new(None), deadline })
    }

    fn retire(&self, cx: &mut App) {
        self.tick.take();
        // The window being updated rejoins the app's list after this frame.
        let image = self.frames.image.clone();
        cx.defer(move |cx| cx.drop_image(image, None));
    }

    fn frame_at(&self, now: Instant) -> (usize, Duration) {
        let image = &self.frames.image;
        let period = image.frame_duration(0);
        if image.frame_count() == 1 { return (0, Duration::ZERO); }
        let elapsed = now.duration_since(self.started.get().unwrap_or(now)).as_nanos();
        let index = elapsed / period.as_nanos() % image.frame_count() as u128;
        let remaining = period.as_nanos() - elapsed % period.as_nanos();
        (index as usize, Duration::from_nanos(remaining as u64))
    }

    fn painted(&self, now: Instant, index: usize) -> Option<&'static str> {
        self.last_frame.set(index);
        let image = &self.frames.image;
        let Some(start) = self.started.get() else {
            self.started.set(Some(now));
            return Some(if image.frame_count() == 1 { "paint" } else { "animation_start" });
        };
        if image.frame_count() == 1 { return None; }
        if self.frames.differs[index] && !self.changed.replace(true) { return Some("animation_second"); }
        let cycle = image.frame_duration(0) * image.frame_count() as u32;
        (now.duration_since(start) >= cycle && !self.looped.replace(true)).then_some("animation_loop")
    }

    fn expired(&self, now: Instant) -> bool {
        !self.changed.get() && self.deadline.is_some_and(|end| now >= end)
    }
}

impl GridPreview {
    pub(super) fn new() -> Self {
        Self { pane: provider::new_pane(), seq: 0, attempted_source: None, still: None, stage: Stage::Idle, held: None }
    }

    pub(super) fn active(&self) -> bool {
        self.still.is_some() || !matches!(self.stage, Stage::Idle)
    }

    pub(super) fn fell_back(&self) -> bool {
        self.attempted_source.is_some() && !self.active()
    }

    pub(super) fn release_hold(&mut self, cx: &mut App) {
        if let Some(old) = self.held.take() { old.picture.retire(cx); }
    }

    pub(super) fn holding(&self) -> bool { self.held.is_some() }

    pub(super) fn retarget(&mut self, keep: bool, cx: &mut App) {
        if !keep { self.release_hold(cx); }
        if keep && let Some(source) = self.attempted_source {
            let visible = self.picture().filter(|p| p.started.get().is_some())
                .or_else(|| self.still.as_ref().filter(|p| p.started.get().is_some())).cloned();
            if let Some(picture) = visible {
                self.release_hold(cx);
                picture.tick.take();
                self.held = Some(Held { source, picture });
            }
        }
        self.attempted_source = None;
        let playing = std::mem::replace(&mut self.stage, Stage::Idle);
        let animation = if let Stage::Playing(pic) = playing { Some(pic) } else { None };
        for picture in animation.into_iter().chain(self.still.take()) {
            if !self.held.as_ref().is_some_and(|h| Rc::ptr_eq(&h.picture, &picture)) { picture.retire(cx); }
        }
    }

    fn stop(&mut self, cx: &mut App) {
        if let Stage::Playing(animation) = &self.stage { animation.retire(cx); }
        self.stage = Stage::Idle;
    }

    fn start(&mut self, source: Source, launch: impl FnOnce(u64, Arc<AtomicBool>) -> Task<()>) {
        self.seq += 1;
        self.attempted_source = Some(source);
        let cancelled = Arc::new(AtomicBool::new(false));
        let task = launch(self.seq, cancelled.clone());
        self.stage = Stage::Loading { _request: Request { cancelled, _task: task } };
    }

    fn finish(&mut self, seq: u64, epoch: u64, frames: Option<Frames>, deadline: Instant) -> bool {
        let Some(source) = self.attempted_source else { return false };
        if self.seq != seq || source.epoch != epoch || !matches!(self.stage, Stage::Loading { .. }) {
            return false;
        }
        match frames {
            Some(frames) if frames.image.frame_count() == 1 => {
                self.still.get_or_insert_with(|| Picture::new(frames, None));
                if !source.animated { self.stage = Stage::Idle; }
            }
            Some(frames) if source.animated => {
                self.stage = Stage::Playing(Picture::new(frames, self.still.is_some().then_some(deadline)));
            }
            _ => self.stage = Stage::Idle,
        }
        true
    }

    fn picture(&self) -> Option<&Rc<Picture>> {
        if let Stage::Playing(animation) = &self.stage && self.still.as_ref().is_none_or(|still| still.started.get().is_some()) {
            return Some(animation);
        }
        self.still.as_ref()
    }

    fn element(&self, p: &Palette, thumb: Option<Arc<RenderImage>>, cx: &Context<Preview>) -> Option<AnyElement> {
        if !self.active() { return None; }
        let visual = if let Some(picture) = self.picture() {
            let (pane, seq) = (self.pane, self.seq);
            let picture = picture.clone();
            let me = cx.weak_entity();
            let playing = matches!(self.stage, Stage::Playing(_));
            canvas(
                |_, _, _| {},
                move |bounds, _, window, cx| {
                    let image = &picture.frames.image;
                    let animated = image.frame_count() > 1;
                    if animated && (!window.is_window_active() || !window.is_visible()) { return; }
                    let fit = ObjectFit::Contain.get_bounds(bounds, image.size(0));
                    if fit.intersect(&window.content_mask().bounds).is_empty() { return; }
                    let now = Instant::now();
                    let (index, delay) = picture.frame_at(now);
                    let expired = picture.expired(now);
                    if expired || window.paint_image(bounds, fit, Default::default(), image.clone(), index, false).is_err() {
                        cx.defer(move |cx| {
                            let _ = me.update(cx, |pv, cx| {
                                if pv.grid.seq == seq && pv.grid.picture().is_some_and(|current| Rc::ptr_eq(current, &picture)) {
                                    preview_trace::grid(pane, seq, if expired { "animation_timeout" } else { "paint_failed" });
                                    pv.grid.stop(cx);
                                    if !animated && let Some(still) = pv.grid.still.take() { still.retire(cx); }
                                    cx.notify();
                                }
                            });
                        });
                        return;
                    }
                    if let Some(event) = picture.painted(now, index) {
                        preview_trace::grid(pane, seq, event);
                    }
                    // A clipped canvas never schedules another tick. Repainting it on scroll resumes playback.
                    if playing {
                        let timer = cx.background_executor().timer(delay.saturating_sub(now.elapsed()));
                        picture.tick.set(Some(cx.spawn(async move |cx| {
                            timer.await;
                            let _ = me.update(cx, |pv, cx| {
                                if pv.grid.seq == seq && matches!(pv.grid.stage, Stage::Playing(_)) { cx.notify(); }
                            });
                        })));
                    }
                },
            )
            .size_full()
            .into_any_element()
        } else if let Some(old) = &self.held {
            let image = old.picture.frames.image.clone();
            let index = old.picture.last_frame.get();
            canvas(|_, _, _| {}, move |bounds, _, window, _| {
                let fit = ObjectFit::Contain.get_bounds(bounds, image.size(index));
                let _ = window.paint_image(bounds, fit, Default::default(), image, index, false);
            }).size_full().into_any_element()
        } else if let Some(image) = thumb {
            img(image).size_full().object_fit(ObjectFit::Contain).into_any_element()
        } else {
            Icon::new(icons::icon_for(Category::Video)).size(px(64.)).text_color(p.text_tertiary).into_any_element()
        };
        Some(div().size_full().flex().items_center().justify_center().overflow_hidden().rounded(theme::RADIUS).bg(p.hover).child(visual).into_any_element())
    }
}

impl Preview {
    pub(super) fn grid_element(&mut self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.grid.active() { return None; }
        let thumb = if self.grid.picture().is_none() && !self.grid.holding() {
            self.target.clone().and_then(|(path, entry)| self.thumb_or_hold(path.parent()?, &entry, PREVIEW_PX, cx))
        } else { None };
        self.grid.element(p, thumb, cx)
    }

    pub fn set_grid_source(&mut self, tab: Option<EntityId>, active: bool, cx: &mut Context<Self>) {
        let source = Source::for_pane(tab, cx.global::<Settings>(), self.is_hidden(), active)
            .filter(|_| !self.large && self.pair.is_none() && !self.in_archive)
            .filter(|_| self.target.as_ref().is_some_and(|(path, e)| !e.is_dir() && !e.is_cloud_placeholder() && provider::candidate(path)));
        if self.grid.held.as_ref().is_some_and(|held| !source.is_some_and(|s| s.tab == held.source.tab && s.epoch == held.source.epoch)) {
            self.grid.release_hold(cx);
        }
        if self.grid.attempted_source == source {
            return;
        }
        cx.notify();
        if let (Some(old), Some(new)) = (self.grid.attempted_source, source) && old.tab == new.tab && old.epoch == new.epoch {
            self.grid.stop(cx);
            self.grid.attempted_source = source;
            if !new.animated && self.grid.still.is_some() { return; }
        } else if self.grid.attempted_source.is_some() {
            self.grid.retarget(false, cx);
        }
        let Some(source) = source else { return };
        let Some((path, _)) = &self.target else { return };
        let path = path.clone();
        self._autoplay_task = None;
        self.stop_player();
        self.hide_host();
        let pane = self.grid.pane;
        self.grid.start(source, |seq, cancelled| {
            preview_trace::grid(pane, seq, "selected");
            let mut deadline = Instant::now() + FIRST;
            cx.spawn(async move |this, cx| {
                let selected = Instant::now();
                let lookup = path.clone();
                let probe = cx.background_executor().spawn(async move { provider::cached(&lookup, source.animated) });
                if let Either::Left((Some((frames, complete)), _)) = select(probe, cx.background_executor().timer(FIRST)).await {
                    let accepted = this.update(cx, |pv, cx| {
                        let settings = cx.global::<Settings>();
                        if !settings.gridthumb_preview || (source.animated && !settings.gridthumb_animated)
                            || !pv.grid.finish(seq, provider::epoch(), Some(frames), deadline)
                        {
                            return false;
                        }
                        if complete && matches!(pv.grid.stage, Stage::Loading { .. }) { pv.grid.stage = Stage::Idle; }
                        pv.grid.release_hold(cx);
                        preview_trace::grid(pane, seq, if complete { "memory_hit" } else { "memory_poster" });
                        cx.notify();
                        true
                    });
                    if !matches!(accepted, Ok(true)) || complete { return; }
                }
                cx.background_executor().timer(Duration::from_millis(100).saturating_sub(selected.elapsed())).await;
                if cancelled.load(Ordering::Acquire) || provider::epoch() != source.epoch { return; }
                preview_trace::grid(pane, seq, "debounced");
                // One sender has its own reserved slot, plus one queued slot for the JPEG and the sequence.
                let (mut tx, mut rx) = mpsc::channel(1);
                // Pause time belongs to this selection. A heartbeat must not
                // occupy either slot reserved for a decoded image.
                let paused = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let credit = paused.clone();
                let _load = cx.background_executor().spawn(async move {
                    provider::load(&path, pane, seq, &cancelled, source.animated, |output| {
                        if cancelled.load(Ordering::Acquire) { return false; }
                        match output {
                            Update::Paused(delay) => {
                                credit.fetch_add(delay.as_nanos() as u64, Ordering::Relaxed);
                                true
                            }
                            update => tx.try_send(update).is_ok(),
                        }
                    });
                });
                let mut upgrading = false;
                loop {
                    let timer = cx.background_executor().timer(deadline.saturating_duration_since(Instant::now()));
                    let event = select(timer, rx.next()).await;
                    deadline += Duration::from_nanos(paused.swap(0, Ordering::Relaxed));
                    let update = match event {
                        Either::Left(_) if Instant::now() < deadline => continue,
                        Either::Right((frames, _)) if Instant::now() < deadline => frames,
                        _ => {
                            preview_trace::grid(pane, seq, if upgrading { "animation_timeout" } else { "timeout" });
                            None
                        }
                    };
                    let (frames, invalidated) = match update {
                        Some(Update::Decoded(image)) => (Some(image), false),
                        Some(Update::SourceChanged) => (None, true),
                        Some(Update::Paused(_)) => unreachable!(),
                        None => (None, false),
                    };
                    let jpeg = frames.as_ref().is_some_and(|frames| frames.image.frame_count() == 1);
                    let received = frames.is_some();
                    let keep_waiting = this.update(cx, |pv, cx| {
                        let settings = cx.global::<Settings>();
                        if !settings.gridthumb_preview || (source.animated && !settings.gridthumb_animated)
                            || !pv.grid.finish(seq, provider::epoch(), frames, deadline)
                        {
                            return false;
                        }
                        pv.grid.release_hold(cx);
                        if invalidated && let Some(old) = pv.grid.still.take() {
                            old.retire(cx);
                            preview_trace::grid(pane, seq, "source_changed");
                        }
                        if jpeg { preview_trace::grid(pane, seq, "ready"); }
                        if !received && !pv.grid.active() { preview_trace::grid(pane, seq, "fallback"); }
                        cx.notify();
                        jpeg && source.animated
                    });
                    if !matches!(keep_waiting, Ok(true)) { break; }
                    upgrading = true;
                    deadline = Instant::now() + UPGRADE;
                }
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, AtomicBool, Duration, EntityId, FIRST, Frames, GridPreview, Instant, Ordering, Settings, Source, Task, UPGRADE, provider};

    fn select_video(grid: &mut GridPreview, tab: u64, epoch: u64) -> (u64, Arc<AtomicBool>) {
        select_source(grid, Source { tab: EntityId::from(tab), epoch, animated: false })
    }

    fn select_source(grid: &mut GridPreview, source: Source) -> (u64, Arc<AtomicBool>) {
        let mut request = None;
        grid.start(source, |seq, cancel| {
            request = Some((seq, cancel));
            Task::ready(())
        });
        request.unwrap()
    }

    fn picture() -> Frames {
        Frames::prepare(provider::Output::Still(image::RgbaImage::new(1, 1)), &AtomicBool::new(false)).unwrap()
    }

    fn motion(count: u8) -> provider::Output {
        let frames = (0..count).map(|i| image::RgbaImage::from_pixel(1, 1, image::Rgba([i / 2, 0, 0, 255]))).collect();
        provider::Output::Animation { frames, frame_time: Duration::from_millis(50) }
    }

    fn sequence() -> Frames {
        Frames::prepare(motion(30), &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn gridthumb_identical_frames_use_a_single_picture_without_a_timer() {
        let identical = provider::Output::Animation {
            frames: vec![image::RgbaImage::new(2, 2); 30], frame_time: Duration::from_millis(50),
        };
        let frames = Frames::prepare(identical, &AtomicBool::new(false)).unwrap();
        assert_eq!(frames.image.frame_count(), 1);
        let mut grid = GridPreview::new();
        let (seq, _) = select_source(&mut grid, Source { tab: EntityId::from(1_u64), epoch: 0, animated: true });
        assert!(grid.finish(seq, 0, Some(frames), Instant::now() + FIRST));
        assert!(grid.finish(seq, 0, None, Instant::now() + FIRST));
        assert_eq!(grid.picture().unwrap().frame_at(Instant::now()).1, Duration::ZERO);
    }

    #[test]
    fn gridthumb_motion_requires_an_enabled_visible_uncovered_active_pane() {
        let tab = Some(EntityId::from(1_u64));
        let mut settings = Settings::default();
        settings.gridthumb_animated = true;
        assert!(Source::for_pane(tab, &settings, false, true).is_none());
        settings.gridthumb_preview = true;
        assert!(Source::for_pane(None, &settings, false, true).is_none());
        assert!(Source::for_pane(tab, &settings, true, true).is_none());
        assert!(!Source::for_pane(tab, &settings, false, false).unwrap().animated);
        assert!(Source::for_pane(tab, &settings, false, true).unwrap().animated);
        settings.gridthumb_animated = false;
        assert!(!Source::for_pane(tab, &settings, false, true).unwrap().animated);
    }

    #[test]
    fn gridthumb_uses_elapsed_time_and_reports_only_changed_and_painted_frames() {
        let mut grid = GridPreview::new();
        let (seq, _) = select_source(&mut grid, Source { tab: EntityId::from(1_u64), epoch: 0, animated: true });
        let start = Instant::now();
        assert!(grid.finish(seq, 0, Some(sequence()), start + FIRST));
        let picture = grid.picture().unwrap();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(picture.frame_at(start), (0, Duration::from_millis(50)));
        assert_eq!(picture.painted(start, 0), Some("animation_start"));
        assert_eq!(picture.frame_at(at(49)), (0, Duration::from_millis(1)));
        assert_eq!(picture.frame_at(at(50)).0, 1);
        assert_eq!(picture.painted(at(50), 1), None, "the first two frames are identical");
        assert_eq!(picture.frame_at(at(163)), (3, Duration::from_millis(37)));
        assert_eq!(picture.painted(at(163), 3), Some("animation_second"));
        assert_eq!(picture.frame_at(at(1499)).0, 29);
        assert_eq!(picture.painted(at(1499), 29), None);
        assert_eq!(picture.frame_at(at(1500)).0, 0);
        assert_eq!(picture.painted(at(1500), 0), Some("animation_loop"));
        assert_eq!(picture.painted(at(3000), 0), None);
    }

    #[test]
    fn gridthumb_upgrade_does_not_skip_a_queued_jpeg_and_needs_a_changed_frame_before_the_deadline() {
        let mut grid = GridPreview::new();
        let (seq, _) = select_source(&mut grid, Source { tab: EntityId::from(1_u64), epoch: 0, animated: true });
        let start = Instant::now();
        let end = start + Duration::from_secs(12);
        assert!(grid.finish(seq, 0, Some(picture()), start + FIRST));
        assert!(grid.finish(seq, 0, Some(sequence()), start + UPGRADE));
        assert_eq!(grid.picture().unwrap().painted(start, 0), Some("paint"));
        let playback = grid.picture().unwrap();
        assert_eq!(playback.painted(start, 0), Some("animation_start"));
        assert!(!playback.expired(end - Duration::from_millis(1)));
        assert!(playback.expired(end));
        assert_eq!(playback.painted(start + Duration::from_millis(100), 2), Some("animation_second"));
        assert!(!playback.expired(end));
    }

    #[test]
    fn gridthumb_failed_upgrade_keeps_the_jpeg_and_rejects_late_motion() {
        let mut grid = GridPreview::new();
        let (seq, cancelled) = select_source(&mut grid, Source { tab: EntityId::from(1_u64), epoch: 0, animated: true });
        let deadline = Instant::now() + UPGRADE;
        let jpeg = picture();
        let id = jpeg.image.id;
        assert!(grid.finish(seq, 0, Some(jpeg), deadline));
        assert!(!cancelled.load(Ordering::Acquire));
        let partial = Frames::prepare(motion(1), &cancelled);
        assert!(partial.is_none());
        assert!(grid.finish(seq, 0, partial, deadline));
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!grid.finish(seq, 0, Some(sequence()), deadline));
        assert!(!grid.fell_back());
        assert_eq!(grid.picture().unwrap().frames.image.id, id);
    }

    #[test]
    fn gridthumb_old_motion_cannot_replace_a_new_selection_or_an_updated_addon() {
        let mut grid = GridPreview::new();
        let (old, cancelled) = select_source(&mut grid, Source { tab: EntityId::from(1_u64), epoch: 0, animated: true });
        let (seq, _) = select_source(&mut grid, Source { tab: EntityId::from(2_u64), epoch: 0, animated: true });
        let end = Instant::now() + FIRST;
        assert!(cancelled.load(Ordering::Acquire));
        assert!(Frames::prepare(motion(30), &cancelled).is_none());
        assert!(!grid.finish(old, 0, Some(sequence()), end));
        assert!(!grid.finish(seq, 1, Some(sequence()), end));
        assert!(grid.picture().is_none());
        assert!(grid.finish(seq, 0, Some(sequence()), end));
        assert_eq!(grid.picture().unwrap().frames.image.frame_count(), 30);
    }

    #[test]
    fn gridthumb_only_the_latest_selection_can_replace_the_loading_view() {
        let mut grid = GridPreview::new();
        let (first_a, cancelled_a) = select_video(&mut grid, 1, 0);
        let (b, cancelled_b) = select_video(&mut grid, 2, 0);
        let (last_a, current) = select_video(&mut grid, 1, 0);
        assert!(cancelled_a.load(Ordering::Acquire) && cancelled_b.load(Ordering::Acquire));
        assert!(!current.load(Ordering::Acquire));
        assert!(first_a < b && b < last_a);
        assert!(!grid.finish(first_a, 0, Some(picture()), Instant::now()));
        assert!(!grid.finish(b, 0, None, Instant::now()));
        assert!(grid.finish(last_a, 0, Some(picture()), Instant::now()));
        assert!(!grid.finish(last_a, 0, None, Instant::now()));
        assert!(grid.active());
    }

    #[test]
    fn gridthumb_discards_the_first_hundred_replies_after_rapid_reselection() {
        let mut grid = GridPreview::new();
        let old: Vec<_> = (0..100).map(|i| select_video(&mut grid, 1 + i % 2, 0)).collect();
        let (last, current) = select_video(&mut grid, 1, 0);
        for (seq, cancelled) in old.into_iter().rev() {
            assert!(cancelled.load(Ordering::Acquire));
            assert!(!grid.finish(seq, 0, Some(picture()), Instant::now()));
        }
        assert!(!current.load(Ordering::Acquire));
        assert!(grid.finish(last, 0, Some(picture()), Instant::now()));
    }

    #[test]
    fn gridthumb_fallback_cancels_the_request_and_rejects_a_late_image() {
        let mut grid = GridPreview::new();
        assert!(!grid.active());
        let (seq, cancel) = select_video(&mut grid, 1, 2);
        assert!(grid.active());
        assert!(grid.finish(seq, 2, None, Instant::now()));
        assert!(cancel.load(Ordering::Acquire));
        assert!(!grid.finish(seq, 2, Some(picture()), Instant::now()));
        assert!(grid.fell_back());
    }

    #[test]
    fn gridthumb_a_closed_pane_releases_only_its_own_subscription() {
        let mut one = GridPreview::new();
        let mut two = GridPreview::new();
        assert_ne!(one.pane, two.pane);
        let (_, cancelled) = select_video(&mut one, 1, 3);
        let (seq, other) = select_video(&mut two, 2, 3);
        drop(one);
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!other.load(Ordering::Acquire));
        assert!(!two.finish(seq, 4, Some(picture()), Instant::now()), "the add-on was replaced");
        drop(two);
        assert!(other.load(Ordering::Acquire));
    }
}
