import { mkdirSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { execFileSync } from 'node:child_process'

const dir = resolve(process.argv[2] ?? 'fixtures')
mkdirSync(dir, {recursive: true})
function media(name, ...args) {
  const cwd = process.platform === 'win32' ? resolve(process.env.SystemRoot, 'Fonts') : '/System/Library/Fonts/Supplemental'
  execFileSync('ffmpeg', ['-nostdin', '-v', 'error', '-n', ...args, resolve(dir, name)], {cwd, stdio:'inherit'})
}
const input = ['-f', 'lavfi', '-i']
media('sample.mp4', ...input, 'testsrc2=size=1920x1080:rate=30:duration=15',
  ...input, 'sine=frequency=440:duration=15', '-vf',
  "drawtext=fontfile=Arial.ttf:text='%{pts\\:hms}':fontsize=108:fontcolor=white:box=1:boxcolor=black:x=(w-tw)/2:y=(h-th)/2",
  '-c:v', 'libx264', '-preset', 'veryfast', '-g', '30', '-c:a', 'aac')
const source = ['-i', resolve(dir,'sample.mp4')]
media('中文 预览.mov', ...source, '-c', 'copy')
media('legacy.avi', ...source, '-an', '-t','5', '-vf','scale=640:360', '-c:v','mpeg4', '-q:v','4')
media('browser.webm', ...source, '-an', '-t','5', '-vf','scale=640:360', '-c:v','libvpx-vp9', '-deadline','realtime','-cpu-used','6')
media('portrait.mp4', ...source, '-vf', 'transpose=1,scale=-2:1080', '-preset', 'ultrafast', '-t','4')
media('short.mp4', ...source, '-t', '0.4', '-c', 'copy')
media('still.png', ...source, '-frames:v', '1')
media('audio.m4a', ...source, '-vn', '-c:a', 'copy')
media('4k.mkv', ...source, '-t', '5', '-vf','scale=3840:2160', '-c:v', 'libx265', '-preset','ultrafast',
  '-x265-params','log-level=error:pools=4', '-an')
writeFileSync(resolve(dir, 'broken.mp4'), 'invalid', {flag:'wx'})
writeFileSync(resolve(dir, 'text.txt'), 'Text preview', {flag:'wx'})
let pdf = '%PDF-1.4\n'
const offsets = []
for (const body of ['/Type /Catalog /Pages 2 0 R','/Type /Pages /Kids [3 0 R] /Count 1',
  '/Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> /Contents 4 0 R',
  '/Length 21 >>\nstream\n0 0 80 80 re 0.5 g f\nendstream\n% <<']) {
  offsets.push(pdf.length)
  pdf += offsets.length + ' 0 obj\n<< ' + body + ' >>\nendobj\n'
}
const xref = pdf.length
pdf += 'xref\n0 5\n0000000000 65535 f \n' + offsets.map(n=>String(n).padStart(10,'0')+' 00000 n \n').join('')
writeFileSync(resolve(dir,'control.pdf'), pdf + 'trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n'+xref+'\n%%EOF\n',{flag:'wx'})
