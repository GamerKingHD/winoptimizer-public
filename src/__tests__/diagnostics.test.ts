import { afterEach, describe, expect, it } from 'vitest'
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks'

import { collectDiagnosticEvidence, listFactKinds, queryEvidenceTimeline } from '../api/diagnostics'

describe('diagnostics api contract', () => {
  afterEach(() => clearMocks())

  it('collects evidence then queries the timeline with the expected arguments', async () => {
    const calls: { cmd: string; args: unknown }[] = []
    mockIPC((cmd, args) => {
      calls.push({ cmd, args })
      if (cmd === 'collect_diagnostic_evidence') return { groupId: 'g1', probes: [] }
      if (cmd === 'query_evidence_timeline') return { facts: [], nextCursor: null }
      return null
    })

    const report = await collectDiagnosticEvidence()
    expect(report.groupId).toBe('g1')
    const page = await queryEvidenceTimeline({ from: 0, to: 10, limit: 200 })
    expect(page.nextCursor).toBeNull()

    expect(calls.map((c) => c.cmd)).toEqual(['collect_diagnostic_evidence', 'query_evidence_timeline'])
    expect(calls[0].args).toEqual({ probeIds: undefined })
    expect((calls[1].args as { query: { limit: number } }).query.limit).toBe(200)
  })

  it('lists fact kinds through list_fact_kinds', async () => {
    const calls: string[] = []
    mockIPC((cmd) => {
      calls.push(cmd)
      if (cmd === 'list_fact_kinds') return [{ id: 'crash.bugcheck', title: 'Bugcheck recorded' }]
      return null
    })

    const kinds = await listFactKinds()
    expect(calls).toEqual(['list_fact_kinds'])
    expect(kinds[0]).toEqual({ id: 'crash.bugcheck', title: 'Bugcheck recorded' })
  })
})
