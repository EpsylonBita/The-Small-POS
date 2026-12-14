// Run in the same directory as the Blender output, with sharp 0.35.4.
const sharp = require('sharp')
const fs = require('node:fs/promises')
const assert = require('node:assert/strict')
const { frames, clips, rest, night } = require('./pip.json')
const name = night ? 'pip-night' : 'pip'
const atlas = name + '-poses.webp'

async function encode() {
  const columns = Math.ceil(Math.sqrt(frames))
  const rows = Math.ceil(frames / columns)
  // Fit the whole strip on 4096px textures. Keep even edges for WebP chroma.
  const size = Math.min(304, 2 * Math.floor(4096 / (2 * columns)))
  const width = columns * size, height = rows * size
  assert.ok(Math.max(width,height) <= 4096)
  assert.equal(rest,0)
  const tiles = Array.from({length:frames}, (_,i)=>({
    input: 'frames/' + String(i+1).padStart(3,'0') + '.png',
    left: i%columns * size, top: Math.floor(i/columns)*size
  }))
  const options = {quality:91, effort:5, alphaQuality:98}
  await sharp(tiles[rest].input).webp(options).toFile(name + '.webp')
  if (size < 304) {
    // Resize before compositing so the filter cannot bleed into adjacent poses.
    for (const tile of tiles) {
      tile.input = await sharp(tile.input).resize(size, size).png().toBuffer()
    }
  }
  await sharp({create:{width,height,channels:4,background:'#0000'}})
    .composite(tiles).webp(options).toFile(atlas)
  const meta = await sharp(atlas).metadata()
  assert.ok(meta.hasAlpha && meta.width===width && meta.height===height)
  for (const timeline of Object.values(clips)) {
    for(const [id,ms] of timeline) assert.ok(id>=0 && id<frames && ms>0)
  }
  const lines = Object.entries(clips).map(([key,value])=>'  "'+key+'": '+JSON.stringify(value))
  await fs.writeFile(name + '-motion.json',[
    '{','  "columns": '+columns+',','  "rows": '+rows+',','  "clips": {',
    lines.map(line=>'  '+line).join(',\n'),'  }','}',''
  ].join('\n'))
  console.log(width,height,frames,(await fs.stat(atlas)).size)
}
encode().catch(err=>{ console.error(err); process.exitCode=1 })
