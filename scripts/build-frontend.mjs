import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync } from 'node:fs'
import { join } from 'node:path'
import { build } from 'vite'

// Cargo watches the entire frontend directory. Even rewriting identical bytes
// reruns tauri-build and recompiles the application.
function sameTree(a, b) {
  if (!existsSync(b)) return false
  const entries = readdirSync(a, { withFileTypes: true })
  const old = new Map(readdirSync(b, { withFileTypes: true }).map(e => [e.name, e]))
  return entries.length === old.size && entries.every(entry => {
    const previous = old.get(entry.name)
    if (!previous) return false
    const left = join(a, entry.name)
    const right = join(b, entry.name)
    if (entry.isDirectory()) return previous.isDirectory() && sameTree(left, right)
    return previous.isFile() && readFileSync(left).equals(readFileSync(right))
  })
}

mkdirSync('.build', { recursive: true })
const output = '.build/frontend'
const staging = mkdtempSync('.build/vite-')
try {
  await build({ build: { outDir: staging } })
  if (process.env.CLEAN_FIRST === '1' || !sameTree(staging, output)) {
    rmSync(output, { recursive: true, force: true })
    renameSync(staging, output)
  } else {
    console.log('Frontend unchanged. Preserving Cargo inputs.')
  }
} finally {
  rmSync(staging, { recursive: true, force: true })
}
