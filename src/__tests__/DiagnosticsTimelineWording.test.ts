import { flushPromises, mount } from '@vue/test-utils'
import { beforeEach, describe, expect, it, vi } from 'vitest'

import DiagnosticsTimeline from '../views/DiagnosticsTimeline.vue'

const mocks = vi.hoisted(() => ({
  listDiagnosticProbes: vi.fn(),
  listFactKinds: vi.fn(),
  collectDiagnosticEvidence: vi.fn(),
  queryEvidenceTimeline: vi.fn(),
  cancelDiagnostics: vi.fn(),
}))

vi.mock('../api/diagnostics', () => ({
  listDiagnosticProbes: mocks.listDiagnosticProbes,
  listFactKinds: mocks.listFactKinds,
  collectDiagnosticEvidence: mocks.collectDiagnosticEvidence,
  queryEvidenceTimeline: mocks.queryEvidenceTimeline,
  cancelDiagnostics: mocks.cancelDiagnostics,
}))

vi.mock('vue-router', () => ({
  useRoute: () => ({ meta: {}, path: '/diagnostics' }),
  useRouter: () => ({ push: vi.fn(), resolve: () => ({ matched: [] }) }),
}))

const shutdownFact = {
  id: 'f1',
  probe: 'power',
  kind: 'power.unexpected_shutdown',
  subject: { kind: 'system', key: 'local' },
  observedAt: Date.now() - 3600_000,
  recordedAt: Date.now(),
  value: { source: 'kernel_power_41' },
  confidence: 'high',
  sourceRef: { type: 'event', channel: 'System', provider: 'Kernel-Power', eventId: 41, recordId: 99 },
  title: 'Unexpected shutdown observed',
  display: { source: 'kernel_power_41' },
}

const bugcheckFact = {
  id: 'f2',
  probe: 'event.crash',
  kind: 'crash.bugcheck',
  subject: { kind: 'system', key: 'local' },
  observedAt: Date.now() - 7200_000,
  recordedAt: Date.now(),
  // Raw u64 numbers are already rounded by JSON.parse; display is authoritative.
  value: { code: 209, p1: 0, p2: 2, p3: 1, p4: 18446735277920000000 },
  confidence: 'high',
  sourceRef: { type: 'event', channel: 'System', provider: 'BugCheck', eventId: 1001, recordId: 100 },
  title: 'Bugcheck recorded',
  display: {
    code: '0x000000D1',
    p1: '0x0000000000000000',
    p2: '0x0000000000000002',
    p3: '0x0000000000000001',
    p4: '0xFFFFF80012345678',
  },
}

function findButton(wrapper: ReturnType<typeof mount>, text: string) {
  return wrapper.findAll('button').find((b) => b.text().includes(text))
}

async function collect(wrapper: ReturnType<typeof mount>) {
  await findButton(wrapper, 'Collect evidence')!.trigger('click')
  await flushPromises()
}

describe('Diagnostics timeline wording', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    mocks.listDiagnosticProbes.mockResolvedValue([
      { id: 'whea', title: 'Hardware error log', cost: 'cheap', requiresAdmin: true, available: true, unavailableReason: null },
    ])
    mocks.listFactKinds.mockResolvedValue([
      { id: 'power.unexpected_shutdown', title: 'Unexpected shutdown observed' },
      { id: 'crash.bugcheck', title: 'Bugcheck recorded' },
      { id: 'servicing.error_signature', title: 'Servicing error signature recorded' },
    ])
    mocks.collectDiagnosticEvidence.mockResolvedValue({
      groupId: 'g1',
      probes: [
        { probeId: 'whea', status: 'denied', factsNew: 0, factsSeen: 0, warnings: ['requires_administrator'], durationMs: 1 },
      ],
    })
    mocks.queryEvidenceTimeline.mockResolvedValue({ facts: [shutdownFact, bugcheckFact], nextCursor: null })
  })

  it('opens idle, then reports skipped admin sources without overclaiming', async () => {
    const wrapper = mount(DiagnosticsTimeline)
    await flushPromises()
    expect(mocks.listDiagnosticProbes).not.toHaveBeenCalled()
    expect(mocks.listFactKinds).not.toHaveBeenCalled()
    expect(mocks.collectDiagnosticEvidence).not.toHaveBeenCalled()
    expect(mocks.queryEvidenceTimeline).not.toHaveBeenCalled()

    expect(findButton(wrapper, 'Collect evidence')).toBeDefined()
    await collect(wrapper)

    expect(wrapper.text()).toContain('1 sources skipped (requires administrator)')
    expect(wrapper.text()).toContain('Unexpected shutdown observed')
    expect(wrapper.text()).not.toMatch(/fixed|problem detected/i)
  })

  it('collapses consecutive identical records into one row with a count', async () => {
    const at = Date.now() - 600_000
    const cbs = (id: string, hresult: string) => ({
      ...bugcheckFact,
      id,
      kind: 'servicing.error_signature',
      observedAt: at,
      value: {},
      sourceRef: { type: 'log_line', log: 'cbs', lineHash: id },
      title: 'Servicing error signature recorded',
      display: { hresult, log: 'cbs' },
    })
    mocks.queryEvidenceTimeline.mockResolvedValueOnce({
      facts: [cbs('a', '0x800F0805'), cbs('b', '0x800F0805'), cbs('c', '0x800F0805'), cbs('d', '0x80070002')],
      nextCursor: null,
    })
    const wrapper = mount(DiagnosticsTimeline)
    await collect(wrapper)

    const rows = wrapper.findAll('button.fact-row')
    expect(rows).toHaveLength(2)
    expect(rows[0].find('.base-badge').text()).toBe('x3')
    expect(rows[0].text()).toContain('0x800F0805')
    expect(rows[1].find('.base-badge').exists()).toBe(false)
  })

  it('shows the server-rendered display strings in rows and detail', async () => {
    const wrapper = mount(DiagnosticsTimeline)
    await collect(wrapper)

    const row = wrapper.findAll('button.fact-row').find((b) => b.text().includes('Bugcheck recorded'))
    expect(row).toBeDefined()
    expect(row!.text()).toContain('code: 0x000000D1')
    await row!.trigger('click')
    const detail = wrapper.find('.detail')
    expect(detail.text()).toContain('p4: 0xFFFFF80012345678')
    expect(detail.text()).toContain('code: 0x000000D1')
    expect(wrapper.text()).not.toContain('18446735277920000000')
  })

  it('re-queries the server when the kind filter changes', async () => {
    const wrapper = mount(DiagnosticsTimeline)
    await collect(wrapper)
    expect(mocks.listFactKinds).toHaveBeenCalledTimes(1)
    const first = mocks.queryEvidenceTimeline.mock.calls[0][0]

    const options = wrapper.find('select[aria-label="Filter by kind"]').findAll('option')
    expect(options.map((o) => o.text())).toContain('Servicing error signature recorded')

    mocks.queryEvidenceTimeline.mockResolvedValueOnce({ facts: [bugcheckFact], nextCursor: null })
    await wrapper.find('select[aria-label="Filter by kind"]').setValue('crash.bugcheck')
    await flushPromises()

    expect(mocks.queryEvidenceTimeline).toHaveBeenCalledTimes(2)
    const query = mocks.queryEvidenceTimeline.mock.calls[1][0]
    expect(query.kinds).toEqual(['crash.bugcheck'])
    expect(query.cursor).toBeUndefined()
    // A filter change captures a fresh 30-day window.
    expect(query.to).toBeGreaterThanOrEqual(first.to)
    expect(query.to - query.from).toBe(first.to - first.from)

    mocks.queryEvidenceTimeline.mockResolvedValueOnce({ facts: [], nextCursor: null })
    await wrapper.find('select[aria-label="Filter by subject kind"]').setValue('volume')
    await flushPromises()
    const subjectQuery = mocks.queryEvidenceTimeline.mock.calls[2][0]
    expect(subjectQuery.kinds).toEqual(['crash.bugcheck'])
    expect(subjectQuery.subjectKind).toBe('volume')
    expect(wrapper.text()).toContain('No records match this filter')
    // Filters stay available so the user can widen them again.
    expect(wrapper.find('select[aria-label="Filter by kind"]').exists()).toBe(true)
    expect(mocks.listFactKinds).toHaveBeenCalledTimes(1)
  })

  it('reuses the captured window for Load more', async () => {
    mocks.queryEvidenceTimeline.mockResolvedValueOnce({ facts: [shutdownFact], nextCursor: 'c1' })
    const wrapper = mount(DiagnosticsTimeline)
    await collect(wrapper)
    const first = mocks.queryEvidenceTimeline.mock.calls[0][0]

    mocks.queryEvidenceTimeline.mockResolvedValueOnce({ facts: [bugcheckFact], nextCursor: null })
    await findButton(wrapper, 'Load more')!.trigger('click')
    await flushPromises()
    const more = mocks.queryEvidenceTimeline.mock.calls[1][0]
    expect(more.cursor).toBe('c1')
    expect(more.from).toBe(first.from)
    expect(more.to).toBe(first.to)
  })

  it('shows Cancel only while collection is in flight', async () => {
    let finish: (v: unknown) => void = () => {}
    mocks.collectDiagnosticEvidence.mockReturnValueOnce(new Promise((resolve) => { finish = resolve }))
    let finishQuery: (v: unknown) => void = () => {}
    mocks.queryEvidenceTimeline.mockReturnValueOnce(new Promise((resolve) => { finishQuery = resolve }))
    const wrapper = mount(DiagnosticsTimeline)
    expect(findButton(wrapper, 'Cancel')).toBeUndefined()

    await findButton(wrapper, 'Collect evidence')!.trigger('click')
    await flushPromises()
    expect(findButton(wrapper, 'Cancel')).toBeDefined()

    finish({ groupId: 'g1', probes: [] })
    await flushPromises()
    // Collection done; the timeline query is still pending.
    expect(findButton(wrapper, 'Cancel')).toBeUndefined()
    finishQuery({ facts: [], nextCursor: null })
    await flushPromises()
    expect(findButton(wrapper, 'Cancel')).toBeUndefined()
  })
})
