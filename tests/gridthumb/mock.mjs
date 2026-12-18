#!/usr/bin/env node
import {createServer} from 'node:http'
import {createInterface} from 'node:readline'
import {fstatSync, readFileSync, mkdirSync, writeFileSync} from 'node:fs'
import {join} from 'node:path'

const scenario = process.env.GRID_MOCK_CASE ?? 'normal'
if (scenario === 'exit') process.exit(1)
const input = createInterface({input: process.stdin})
input.once('close', () => process.exit())
input.once('line', async line => {
  const {token, session, cacheDir} = JSON.parse(line)
  if (scenario === 'diagnostics') {
    if (fstatSync(2).isCharacterDevice()) process.exit(2)
    await new Promise(resolve => process.stderr.write(Buffer.alloc(256 * 1024, 120), resolve))
  }
  const image = readFileSync(process.env.GRID_MOCK_IMAGE)
  let p = 2
  while (p+9 < image.length && image[p] === 255) {
    if ([192,193,194].includes(image[p+1])) break
    p += 2 + image.readUInt16BE(p+2)
  }
  const height = image.readUInt16BE(p+5), width = image.readUInt16BE(p+7)
  const folder = join(cacheDir, 'assets', 'abcd')
  mkdirSync(folder, {recursive:true})
  writeFileSync(join(folder,'grid.jpg'), image)
  const sequence = ['progressive','broken-upgrade','broken-hit','direct-hit','failed-upgrade','source-changed'].includes(scenario)
  if (sequence) {
    const avif = scenario.startsWith('broken') ? Buffer.from('truncated') : readFileSync(process.env.GRID_MOCK_AVIF)
    writeFileSync(join(folder,'grid.avif'), avif)
  }
  const tickets = new Map()
  const server = createServer(async (req,res) => {
    if (req.headers.authorization !== 'Bearer '+token || req.url !== '/rpc' || req.method !== 'POST') {
      res.writeHead(403).end()
      return
    }
    let body = ''
    for await (const chunk of req) body += chunk
    const {id, method, params} = JSON.parse(body)
    const send = result => {
      const data = JSON.stringify({jsonrpc:'2.0', id, result})
      res.writeHead(200, {'Content-Type':'application/json','Content-Length':Buffer.byteLength(data)}).end(data)
    }
    if (scenario === 'redirect') return res.writeHead(307, {Location:'/never'}).end()
    if (scenario === 'oversize') return send({padding:'x'.repeat(65536)})
    switch (method) {
      case 'capabilities': return send({protocolMajor:1,version:'mock',
        formats:sequence ? ['image/jpeg','image/avif-sequence'] : ['image/jpeg']})
      case 'preview.submit':
        if (scenario === 'broken-hit' && tickets.size > 0) {
          if (tickets.has(params.ticket) || params.seq <= tickets.values().next().value.seq ||
              params.mode !== 'static' || tickets.size !== 1) return send({accepted:false})
        }
        tickets.set(params.ticket, {seq:params.seq, order:tickets.size,
          animate:sequence && params.mode === 'auto' && params.formats.includes('image/avif-sequence')})
        return send({accepted:true})
      case 'preview.cancel':
        return send({cancelled:true})
      case 'preview.wait': {
        const {ticket} = params
        const {seq,order,animate} = tickets.get(ticket)
        const delay = scenario === 'slow' ? 12000 : scenario === 'reorder' ? [650,300,10][order%3] : 0
        const artifact = {relativePath:scenario === 'traversal' ? '../grid.jpg' : 'assets/abcd/grid.jpg',
          format:'image/jpeg', width, height}
        if (animate) {
          if (!scenario.endsWith('-hit') && params.after === 0) {
            return send({ticket,seq,rev:2,state:'ready',final:false,artifact})
          }
          if (scenario === 'failed-upgrade') return send({ticket,seq,rev:3,final:true,state:'failed',reason:'decode_failed'})
          if (scenario === 'source-changed') return send({ticket,seq,rev:3,final:true,state:'failed',reason:'source_changed'})
          return send({ticket,seq,rev:3,final:true,state:'ready',cacheHit:scenario.endsWith('-hit'),
            artifact:{...artifact,relativePath:'assets/abcd/grid.avif',format:'image/avif-sequence'}})
        }
        const result = scenario === 'error' ? {state:'failed',reason:'decode_failed'} : {state:'ready',artifact}
        return setTimeout(()=>send({ticket,seq,rev:1,final:true,...result}),delay)
      }
      default: return res.writeHead(400).end()
    }
  })
  server.listen(0,'127.0.0.1',()=>console.log(JSON.stringify({
    protocolMajor:scenario === 'bad-version' ? 2 : 1, session, port:server.address().port
  })))
})
