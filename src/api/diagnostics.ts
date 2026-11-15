import { invoke } from '@tauri-apps/api/core'

// Wire types mirror the Rust serde output of src-tauri/src/diagnostics (camelCase).

export type ProbeCost = 'cheap' | 'moderate' | 'expensive'

export type ProbeStatus = 'ok' | 'partial' | 'denied' | 'timed_out' | 'cancelled' | 'failed'

export type SubjectKind =
  | 'system'
  | 'service'
  | 'device'
  | 'volume'
  | 'disk'
  | 'update'
  | 'adapter'
  | 'component'

export type EvidenceConfidence = 'high' | 'medium' | 'low' | 'unknown'

export interface ProbeInfo {
  id: string
  title: string
  cost: ProbeCost
  requiresAdmin: boolean
  available: boolean
  unavailableReason: string | null
}

export interface ProbeRunSummary {
  probeId: string
  status: ProbeStatus
  factsNew: number
  factsSeen: number
  warnings: string[]
  durationMs: number
}

export interface CollectionReport {
  groupId: string
  probes: ProbeRunSummary[]
}

export interface Subject {
  kind: SubjectKind
  key: string
}

export type SourceRef =
  | { type: 'event'; channel: string; provider: string; eventId: number; recordId: number }
  | { type: 'log_line'; log: string; lineHash: string }
  | { type: 'registry'; keyClass: string }
  | { type: 'snapshot'; source: string }

export interface Fact {
  id: string
  probe: string
  kind: string
  subject: Subject
  /** Unix epoch milliseconds. */
  observedAt: number
  recordedAt: number
  /**
   * Typed per-kind object. Numeric members are u64 on the Rust side (for example
   * bugcheck parameters) and may exceed 2^53, so the raw numbers here are NOT
   * exact: JSON.parse has already rounded them. Never display or compute with
   * them; use `FactDto.display`, which is authoritative.
   */
  value: Record<string, unknown>
  confidence: EvidenceConfidence
  sourceRef: SourceRef
}

/** A fact as returned by `query_evidence_timeline`. */
export interface FactDto extends Fact {
  /** Display title of the fact kind (falls back to the kind id). */
  title: string
  /**
   * One server-rendered string per value field: codes and HRESULTs in hex,
   * bugcheck parameters as 16-digit hex, lists joined with ", ".
   */
  display: Record<string, string>
}

export interface FactKindInfo {
  id: string
  title: string
}

export interface TimelineQuery {
  from: number
  to: number
  kinds?: string[]
  subjectKind?: SubjectKind
  subjectKey?: string
  cursor?: string
  limit: number
}

export interface TimelinePage {
  facts: FactDto[]
  nextCursor: string | null
}

export const listDiagnosticProbes = () =>
  invoke<ProbeInfo[]>('list_diagnostic_probes')

export const listFactKinds = () =>
  invoke<FactKindInfo[]>('list_fact_kinds')

export const collectDiagnosticEvidence = (probeIds?: string[]) =>
  invoke<CollectionReport>('collect_diagnostic_evidence', { probeIds })

export const queryEvidenceTimeline = (query: TimelineQuery) =>
  invoke<TimelinePage>('query_evidence_timeline', { query })

export const cancelDiagnostics = () =>
  invoke<void>('cancel_diagnostics')
