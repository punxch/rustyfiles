import assert from 'node:assert/strict'
import {spawn} from 'node:child_process'
import {mkdtempSync, readFileSync, rmSync} from 'node:fs'
import {tmpdir} from 'node:os'
import {join} from 'node:path'
import {createInterface} from 'node:readline'
import {once} from 'node:events'
import {fileURLToPath} from 'node:url'
import {test} from 'node:test'

const v = JSON.parse(readFileSync(new URL('v1.json', import.meta.url)))
test('A, B, A have distinct subscriptions even if the first A finishes last', async t => {
  const cacheDir = mkdtempSync(join(tmpdir(), 'gridthumb-test-'))
  const child = spawn(process.execPath,[fileURLToPath(new URL('mock.mjs', import.meta.url))],
    {env:{...process.env, GRID_MOCK_CASE:'reorder'}, stdio:['pipe','pipe','inherit']})
  const ended = once(child, 'exit')
  t.after(async () => {
    child.stdin.end()
    await ended
    rmSync(cacheDir, {recursive:true})
  })
  const line = once(createInterface({input:child.stdout}), 'line')
  child.stdin.write(JSON.stringify({...v.init, cacheDir})+'\n')
  const hello = JSON.parse((await Promise.race([line, ended]))[0])
  assert.equal(hello.session, v.init.session)
  async function rpc(example, fields) {
    const resp = await fetch('http://127.0.0.1:'+hello.port+'/rpc', {
      method:'POST', headers:{authorization:'Bearer '+v.init.token,'content-type':'application/json'},
      body:JSON.stringify({...example,params:{...example.params,...fields}})
    })
    const reply = await resp.json()
    assert.equal(reply.id, example.id)
    return reply.result
  }
  const order = [], waits = []
  for (const [i, path] of ['A','B','A'].entries()) {
    const seq = i+1, ticket = 't'+seq
    assert.ok((await rpc(v.submit, {path,seq,ticket})).accepted)
    waits.push(rpc(v.wait,{ticket}).then(r => order.push(r.seq)))
    if (i < 2) await rpc(v.cancel, {seq,ticket})
  }
  await Promise.all(waits)
  assert.deepEqual(order, [3,2,1])
})
