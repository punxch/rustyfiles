use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::{Either, select};

use super::*;
use crate::{preview_provider as provider, preview_trace};

pub(super) struct GridPreview {
    pane: u64,
    seq: u64,
    attempted_source: Option<(EntityId, u64)>,
    state: State,
}

enum State {
    Native,
    Loading { cancelled: Arc<AtomicBool>, _task: Task<()> },
    Ready { image: Arc<RenderImage>, painted: Rc<Cell<bool>> },
}

impl Drop for State {
    fn drop(&mut self) {
        // Dropping the GPUI task alone cannot stop a blocking RPC already running on another thread.
        if let Self::Loading { cancelled, .. } = self {
            cancelled.store(true, Ordering::Release);
        }
    }
}

impl GridPreview {
    pub(super) fn new() -> Self {
        Self { pane: provider::new_pane(), seq: 0, attempted_source: None, state: State::Native }
    }

    pub(super) fn active(&self) -> bool {
        !matches!(self.state, State::Native)
    }

    pub(super) fn fell_back(&self) -> bool {
        self.attempted_source.is_some() && !self.active()
    }

    pub(super) fn clear(&mut self, cx: &mut App) {
        self.attempted_source = None;
        self.show_native(cx);
    }

    fn show_native(&mut self, cx: &mut App) {
        if let State::Ready { image, .. } = &self.state {
            // The window being updated rejoins the app's list after this frame.
            let image = image.clone();
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        self.state = State::Native;
    }

    fn start(&mut self, source: (EntityId, u64), launch: impl FnOnce(u64, Arc<AtomicBool>) -> Task<()>) {
        self.seq += 1;
        self.attempted_source = Some(source);
        let cancelled = Arc::new(AtomicBool::new(false));
        let task = launch(self.seq, cancelled.clone());
        self.state = State::Loading { cancelled, _task: task };
    }

    fn finish(&mut self, seq: u64, epoch: u64, image: Option<Arc<RenderImage>>) -> bool {
        if self.seq != seq || self.attempted_source.is_none_or(|(_, e)| e != epoch) || !matches!(self.state, State::Loading { .. }) {
            return false;
        }
        self.state = match image {
            Some(image) => State::Ready { image, painted: Default::default() },
            None => State::Native,
        };
        true
    }

    pub(super) fn element(&self, p: &Palette, cx: &Context<Preview>) -> Option<AnyElement> {
        let visual = match &self.state {
            State::Native => return None,
            State::Loading { .. } => div().text_sm().text_color(p.text_secondary).child(t!("Yükleniyor…")).into_any_element(),
            State::Ready { image, painted } => {
                let (pane, seq) = (self.pane, self.seq);
                let image = image.clone();
                let painted = painted.clone();
                let me = cx.weak_entity();
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        let fit = ObjectFit::Contain.get_bounds(bounds, image.size(0));
                        if fit.intersect(&window.content_mask().bounds).is_empty() {
                            return;
                        }
                        if window.paint_image(bounds, fit, Default::default(), image, 0, false).is_err() {
                            cx.defer(move |cx| {
                                let _ = me.update(cx, |pv, cx| {
                                    if pv.grid.seq == seq && pv.grid.active() {
                                        preview_trace::grid(pane, seq, "paint_failed");
                                        pv.grid.show_native(cx);
                                        cx.notify();
                                    }
                                });
                            });
                        } else if !painted.replace(true) {
                            preview_trace::grid(pane, seq, "paint");
                        }
                    },
                )
                .size_full()
                .into_any_element()
            }
        };
        Some(div().size_full().flex().items_center().justify_center().overflow_hidden().rounded(theme::RADIUS).bg(p.hover).child(visual).into_any_element())
    }
}

impl Preview {
    pub fn set_grid_source(&mut self, tab: Option<EntityId>, cx: &mut Context<Self>) {
        let source = tab
            .filter(|_| cx.global::<crate::settings::Settings>().gridthumb_preview && !self.large && self.pair.is_none() && !self.in_archive)
            .filter(|_| self.target.as_ref().is_some_and(|(path, e)| !e.is_dir() && !e.is_cloud_placeholder() && provider::candidate(path)))
            .map(|tab| (tab, provider::epoch()));
        if self.grid.attempted_source == source {
            return;
        }
        self.grid.clear(cx);
        cx.notify();
        let Some(source) = source else { return };
        let Some((path, _)) = &self.target else { return };
        let path = path.clone();
        self._autoplay_task = None;
        self.stop_player();
        self.hide_host();
        self.last_thumb = None;
        let pane = self.grid.pane;
        self.grid.start(source, |seq, cancelled| {
            preview_trace::grid(pane, seq, "selected");
            let deadline = cx.background_executor().timer(Duration::from_secs(8));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let load = cx.background_executor().spawn(async move {
                    let rgba = provider::load(&path, pane, seq, &cancelled)?;
                    let frame = ImageFrame::from_rgba(rgba, Duration::ZERO).ok()?;
                    Some(Arc::new(RenderImage::from_frames([frame])))
                });
                let image = match select(deadline, load).await {
                    Either::Left(_) => {
                        preview_trace::grid(pane, seq, "timeout");
                        None
                    }
                    Either::Right((image, _)) => image,
                };
                let _ = this.update(cx, |pv, cx| {
                    if cx.global::<crate::settings::Settings>().gridthumb_preview && pv.grid.finish(seq, provider::epoch(), image) {
                        preview_trace::grid(pane, seq, if pv.grid.active() { "ready" } else { "fallback" });
                        cx.notify();
                    }
                });
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, AtomicBool, Duration, EntityId, GridPreview, ImageFrame, Ordering, RenderImage, Task};

    fn select_video(grid: &mut GridPreview, tab: u64, epoch: u64) -> (u64, Arc<AtomicBool>) {
        let mut request = None;
        grid.start((EntityId::from(tab), epoch), |seq, cancel| {
            request = Some((seq, cancel));
            Task::ready(())
        });
        request.unwrap()
    }

    fn picture() -> Arc<RenderImage> {
        let frame = ImageFrame::from_rgba(image::RgbaImage::new(1, 1), Duration::ZERO).unwrap();
        Arc::new(RenderImage::from_frames([frame]))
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
        assert!(!grid.finish(first_a, 0, Some(picture())));
        assert!(!grid.finish(b, 0, None));
        assert!(grid.finish(last_a, 0, Some(picture())));
        assert!(!grid.finish(last_a, 0, None));
        assert!(grid.active());
    }

    #[test]
    fn gridthumb_discards_the_first_hundred_replies_after_rapid_reselection() {
        let mut grid = GridPreview::new();
        let old: Vec<_> = (0..100).map(|i| select_video(&mut grid, 1 + i % 2, 0)).collect();
        let (last, current) = select_video(&mut grid, 1, 0);
        for (seq, cancelled) in old.into_iter().rev() {
            assert!(cancelled.load(Ordering::Acquire));
            assert!(!grid.finish(seq, 0, Some(picture())));
        }
        assert!(!current.load(Ordering::Acquire));
        assert!(grid.finish(last, 0, Some(picture())));
    }

    #[test]
    fn gridthumb_fallback_cancels_the_request_and_rejects_a_late_image() {
        let mut grid = GridPreview::new();
        assert!(!grid.active());
        let (seq, cancel) = select_video(&mut grid, 1, 2);
        assert!(grid.active());
        assert!(grid.finish(seq, 2, None));
        assert!(cancel.load(Ordering::Acquire));
        assert!(!grid.finish(seq, 2, Some(picture())));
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
        assert!(!two.finish(seq, 4, Some(picture())), "the add-on was replaced");
        drop(two);
        assert!(other.load(Ordering::Acquire));
    }
}
