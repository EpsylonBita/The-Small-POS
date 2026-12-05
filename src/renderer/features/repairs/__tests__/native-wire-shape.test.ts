import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

// Repair simulation #148 and #152 (03/12/2026): two field-name mismatches between the native commands and the
// renderer contract. Every applied command looked failed on screen (#148, the native snapshot sent snake_case
// fields), and every estimate was refused before it left the till (#152, the native input expected camelCase).
// The Rust unit tests pin the same shapes; this one runs without a Rust build.
const nativeCommands = readFileSync(resolve(__dirname, '../../../../../src-tauri/src/commands/repairs.rs'), 'utf8')
const contracts = readFileSync(resolve(__dirname, '../contracts.ts'), 'utf8')

const camel = (name: string) => name.replace(/_([a-z0-9])/g, (_, letter: string) => letter.toUpperCase())

function serdeAttributes(source: string, declaration: string): string {
  const at = source.indexOf(declaration)
  expect(at, declaration).toBeGreaterThan(0)
  // Everything between the previous item and this declaration: its attributes, which rustfmt may
  // spread over several lines (`#[serde(\n    tag = "kind",\n ...)]`), and doc comments.
  const before = source.slice(0, at)
  const previousItemEnd = Math.max(before.lastIndexOf('}\n'), before.lastIndexOf(';\n'))
  return before
    .slice(previousItemEnd + 2)
    .replace(/^\s*\/\/.*$/gm, '')
    .replace(/\s+/g, ' ')
    .trim()
}

function rustFields(body: string): string[] {
  return [...body.matchAll(/^\s*(?:pub\(crate\)\s+)?([a-z_][a-z0-9_]*)\s*:/gm)].map((match) => match[1]!)
}

function block(source: string, start: string): string {
  const at = source.indexOf(start)
  expect(at, start).toBeGreaterThan(0)
  const open = source.indexOf('{', at)
  let depth = 0
  for (let index = open; index < source.length; index += 1) {
    if (source[index] === '{') depth += 1
    if (source[index] === '}') depth -= 1
    if (depth === 0) return source.slice(open + 1, index)
  }
  throw new Error(`unterminated ${start}`)
}

function tsKeys(body: string): string[] {
  return [...body.matchAll(/^\s*([A-Za-z_][A-Za-z0-9_]*)\??\s*:/gm)].map((match) => match[1]!)
}

describe('native repair wire shapes match the renderer contract', () => {
  it('reads estimate lines with the field names the renderer sends (#152)', () => {
    const declaration = 'pub(crate) struct RepairEstimateLineCommandInput'
    const attributes = serdeAttributes(nativeCommands, declaration)
    const rename = /rename_all\s*=\s*"camelCase"/.test(attributes) ? camel : (name: string) => name
    const nativeKeys = rustFields(block(nativeCommands, declaration)).map(rename).sort()
    const rendererKeys = tsKeys(block(contracts, 'export interface RepairEstimateLineCommandInput')).sort()

    expect(nativeKeys).toEqual(rendererKeys)
  })

  it('answers an applied command with the field names the renderer reads (#148)', () => {
    const declaration = 'pub(crate) enum RepairCommandSnapshot'
    const attributes = serdeAttributes(nativeCommands, declaration)
    const rename = /rename_all_fields\s*=\s*"camelCase"/.test(attributes) ? camel : (name: string) => name
    const applied = block(block(nativeCommands, declaration), 'Applied')
    const nativeKeys = ['kind', ...rustFields(applied).map(rename)].sort()

    // The first member of the union is the applied snapshot.
    const snapshot = contracts.slice(contracts.indexOf('export type RepairCommandSnapshot'))
    const rendererKeys = tsKeys(block(snapshot, '|')).sort()
    expect(rendererKeys).toContain('scopeToken')

    expect(nativeKeys).toEqual(rendererKeys)
  })
})
