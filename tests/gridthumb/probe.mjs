import {spawn, execFileSync} from 'node:child_process'
import {randomBytes} from 'node:crypto'
import {once} from 'node:events'
import {copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync, utimesSync} from 'node:fs'
import {createInterface} from 'node:readline'
import {join, resolve} from 'node:path'
import {tmpdir} from 'node:os'
import {setTimeout as delay} from 'node:timers/promises'
import assert from 'node:assert/strict'

const program = resolve(process.argv[2])
const fixtures = resolve(process.argv[3])
const samples = Number(process.argv[4] ?? 30)
const soakSeconds = Number(process.argv[5] ?? 0)
const contract = JSON.parse(readFileSync(new URL('v1.json',import.meta.url)))
const root = mkdtempSync(join(tmpdir(),'rf-preview-'))
const token = randomBytes(32).toString('hex')
const session = randomBytes(16).toString('hex')
const started = performance.now()
const proc = spawn(program, ['serve','--transport','http'], {
  env:{...process.env,PATH:process.platform === 'win32' ? process.env.SystemRoot+'\\System32' : '/usr/bin:/bin'},
  windowsHide:true
})
const exit = once(proc,'exit')
let errors = ''
proc.stderr.on('data',chunk=>{ errors+=chunk })
const reader = createInterface({input:proc.stdout})
const first = once(reader,'line')
proc.stdin.write(JSON.stringify({token,session,cacheDir:root,protocolMajor:1})+'\n')
let calls = 0, seq = 0, endpoint
const metrics = {miss:[],hit:[],failures:0}
async function rpc(example, fields={}, auth=token) {
  const id = String(++calls)
  const response = await fetch(endpoint,{method:'POST',redirect:'error',signal:AbortSignal.timeout(3000),
    headers:{authorization:'Bearer '+auth,'content-type':'application/json'},
    body:JSON.stringify({...example, id, params:{...example.params,...fields}})})
  if (auth !== token) return response.status
  assert.equal(response.status,200)
  const reply = await response.json()
  assert.equal(reply.id,id)
  assert.equal(reply.jsonrpc,'2.0')
  assert.ok(!reply.error, JSON.stringify(reply.error))
  return reply.result
}
async function grid(name,expected,source=join(fixtures,name)) {
  const start = performance.now()
  const id = {pane:'right',ticket:'ticket-'+(++seq),seq}
  const submitted = await rpc(contract.submit,{...id,path:source})
  assert.equal(submitted.accepted,true)
  let after = 0
  try {
    while (performance.now()-start < 8000) {
      const r = await rpc(contract.wait,{ticket:id.ticket,after})
      assert.equal(r.seq,id.seq)
      assert.equal(r.ticket,id.ticket)
      assert.ok(r.rev >= after)
      after = r.rev
      if (!r.final) continue
      if (expected === 'failed') {
        assert.equal(r.state,'failed')
        return {name,reason:r.reason}
      }
      assert.equal(r.state,'ready',JSON.stringify(r))
      assert.equal(r.artifact.format,'image/jpeg')
      assert.equal(r.artifact.height,480)
      assert.match(r.artifact.relativePath,/^assets\/[0-9a-f]+\/grid\.jpg$/)
      const file = join(root,r.artifact.relativePath)
      const jpeg = readFileSync(file)
      assert.equal(jpeg.readUInt16BE(),0xffd8)
      assert.equal(jpeg.readUInt16BE(jpeg.length-2),0xffd9)
      const ms = +(performance.now()-start).toFixed(2)
      const hit = r.cacheHit ? 'hit' : 'miss'
      if (expected) assert.equal(hit,expected)
      return {ms,hit,name,width:r.artifact.width,file}
    }
    throw new Error('Static deadline exceeded')
  } finally {
    await rpc(contract.cancel,id)
  }
}
function log(data) { console.log(JSON.stringify(data)) }
try {
  const hello = JSON.parse((await Promise.race([first,exit]))[0])
  assert.equal(hello.protocolMajor,1)
  assert.equal(hello.session,session)
  endpoint = 'http://127.0.0.1:'+hello.port+'/rpc'
  assert.deepEqual((await rpc(contract.capabilities)).formats,['image/jpeg'])
  log({startupMs:Math.round(performance.now()-started),pid:proc.pid})
  assert.equal(await rpc(contract.capabilities,{},'wrong'),401)
  for (const name of ['sample.mp4','4k.mkv','中文 预览.mov','portrait.mp4','short.mp4']) {
    const {file,...info} = await grid(name,'miss')
    const dims = execFileSync('ffprobe',['-v','error','-show_entries','stream=width,height','-of','csv=p=0',file],{encoding:'utf8'}).trim()
    assert.equal(dims, info.width+',480')
    log(info)
  }
  for (const name of ['broken.mp4','audio.m4a','control.pdf','still.png','text.txt']) log(await grid(name,'failed'))
  const test = join(root,'source.mp4')
  copyFileSync(join(fixtures,'sample.mp4'),test)
  const firstResult = await grid('copy','miss',test)
  writeFileSync(firstResult.file,'truncated')
  await grid('rebuilt','miss',test)
  await grid('warm','hit',test)
  const base = Math.floor(Date.now()/1000)-samples-5
  for (let i=0;i<samples;i++) {
    utimesSync(test,base+i,base+i)
    for (const expected of ['miss','hit']) {
      const {ms,hit} = await grid('copy',expected,test)
      metrics[hit].push(ms)
    }
  }
  log(metrics)
  const soak = performance.now()
  let total=0
  while (performance.now()-soak < soakSeconds*1000) {
    await grid('sample.mp4','hit')
    total++
    if (total%100===0) log({total,seconds:Math.floor((performance.now()-soak)/1000)})
    await delay(150)
  }
  if (soakSeconds) {
    const idle = performance.now()
    const expired = AbortSignal.timeout(68000)
    await Promise.race([exit, once(expired,'abort').then(()=>{throw new Error('Idle shutdown missed')})])
    log({total,idleExitMs:Math.round(performance.now()-idle)})
  }
  assert.equal(errors.includes(token),false)
  assert.equal(errors.includes(fixtures),false)
  log({ok:true,calls,seq})
} catch(e) {
  metrics.failures++
  log(metrics)
  throw e
} finally {
  proc.stdin.end()
  const kill = setTimeout(()=>proc.kill(),4000)
  const [code] = await exit
  clearTimeout(kill)
  rmSync(root,{recursive:true})
  assert.equal(code,0)
}
