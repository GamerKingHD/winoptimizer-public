<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import {
  cancelDiagnostics,
  collectDiagnosticEvidence,
  listDiagnosticProbes,
  listFactKinds,
  queryEvidenceTimeline,
  type CollectionReport,
  type FactDto,
  type FactKindInfo,
  type ProbeInfo,
  type ProbeStatus,
  type SubjectKind,
  type TimelineQuery,
} from '../api/diagnostics'
import AppHeader from '../components/AppHeader.vue'
import BaseBadge from '../components/BaseBadge.vue'
import BaseButton from '../components/BaseButton.vue'
import BaseCard from '../components/BaseCard.vue'
import EmptyState from '../components/EmptyState.vue'
import ResultsBanner from '../components/ResultsBanner.vue'
import { failure, type ActionFeedback } from '../utils/feedback'

const DAY_MS = 86_400_000
const PAGE_LIMIT = 200

const SUBJECT_KINDS: SubjectKind[] = [
  'system', 'service', 'device', 'volume', 'disk', 'update', 'adapter', 'component',
]

const STATUS_LABELS: Record<ProbeStatus, string> = {
  ok: 'Collected',
  partial: 'Partially collected',
  denied: 'Skipped',
  timed_out: 'Timed out',
  cancelled: 'Cancelled',
  failed: 'Could not read',
}

const STATUS_VARIANTS: Record<ProbeStatus, 'success' | 'warning' | 'danger' | 'default'> = {
  ok: 'success',
  partial: 'warning',
  denied: 'default',
  timed_out: 'warning',
  cancelled: 'default',
  failed: 'danger',
}

const probes = ref<ProbeInfo[]>([])
const kinds = ref<FactKindInfo[]>([])
const report = ref<CollectionReport | null>(null)
const facts = ref<FactDto[]>([])
const nextCursor = ref<string | null>(null)
const running = ref(false)
const collecting = ref(false)
const loadingMore = ref(false)
const hasLoaded = ref(false)
const feedback = ref<ActionFeedback | null>(null)
const kindFilter = ref('')
const subjectKindFilter = ref('')
const selected = ref<FactDto | null>(null)
// Time window captured once per collect or filter change and reused by Load more.
const timeWindow = ref<{ from: number; to: number } | null>(null)
// Increments per new result set so a stale response never overwrites a newer one.
let querySeq = 0

const probeTitle = (id: string) => probes.value.find((p) => p.id === id)?.title ?? id

const filterActive = computed(() => kindFilter.value !== '' || subjectKindFilter.value !== '')

const skippedAdminCount = computed(
  () =>
    report.value?.probes.filter(
      (p) => p.status === 'denied' && p.warnings.includes('requires_administrator'),
    ).length ?? 0,
)

// Consecutive records with the same kind, subject and values (for example
// one servicing-log HRESULT repeated on many lines) collapse into one row.
function rowKey(fact: FactDto) {
  return `${fact.kind}|${fact.subject.kind}|${fact.subject.key}|${describeValue(fact)}`
}

const days = computed(() => {
  const groups: { day: string; rows: { fact: FactDto; count: number }[] }[] = []
  for (const fact of facts.value) {
    const day = new Date(fact.observedAt).toLocaleDateString()
    let group = groups[groups.length - 1]
    if (!group || group.day !== day) {
      group = { day, rows: [] }
      groups.push(group)
    }
    const prev = group.rows[group.rows.length - 1]
    if (prev && rowKey(prev.fact) === rowKey(fact)) prev.count += 1
    else group.rows.push({ fact, count: 1 })
  }
  return groups
})

function timeOf(fact: FactDto) {
  return new Date(fact.observedAt).toLocaleTimeString()
}

function captureWindow() {
  const to = Date.now()
  timeWindow.value = { from: to - 30 * DAY_MS, to }
}

function buildQuery(cursor?: string): TimelineQuery {
  const { from, to } = timeWindow.value ?? { from: 0, to: Date.now() }
  return {
    from,
    to,
    kinds: kindFilter.value ? [kindFilter.value] : undefined,
    subjectKind: (subjectKindFilter.value || undefined) as SubjectKind | undefined,
    cursor,
    limit: PAGE_LIMIT,
  }
}

/** Loads the kind list once, on first collect or first use of the filter. */
async function ensureKinds() {
  if (kinds.value.length > 0) return
  try {
    kinds.value = await listFactKinds()
  } catch (e) {
    feedback.value = failure('Could not load record kinds', e)
  }
}

/** Replaces the timeline with the first page for the current window and filters. */
async function reload() {
  const seq = ++querySeq
  const page = await queryEvidenceTimeline(buildQuery())
  if (seq !== querySeq) return
  facts.value = page.facts
  nextCursor.value = page.nextCursor
  selected.value = null
}

async function collect() {
  running.value = true
  feedback.value = null
  try {
    probes.value = await listDiagnosticProbes()
    collecting.value = true
    try {
      report.value = await collectDiagnosticEvidence()
    } finally {
      collecting.value = false
    }
    await ensureKinds()
    captureWindow()
    await reload()
    hasLoaded.value = true
  } catch (e) {
    feedback.value = failure('Could not collect evidence', e)
  } finally {
    running.value = false
  }
}

watch([kindFilter, subjectKindFilter], async () => {
  if (!hasLoaded.value) return
  captureWindow()
  try {
    await reload()
  } catch (e) {
    feedback.value = failure('Could not filter records', e)
  }
})

async function loadMore() {
  if (!nextCursor.value) return
  const seq = querySeq
  loadingMore.value = true
  try {
    const page = await queryEvidenceTimeline(buildQuery(nextCursor.value))
    if (seq !== querySeq) return
    facts.value = [...facts.value, ...page.facts]
    nextCursor.value = page.nextCursor
  } catch (e) {
    feedback.value = failure('Could not load more records', e)
  } finally {
    loadingMore.value = false
  }
}

async function cancel() {
  try {
    await cancelDiagnostics()
  } catch (e) {
    feedback.value = failure('Could not cancel collection', e)
  }
}

function describeValue(fact: FactDto) {
  // `display` is rendered server-side; raw u64 numbers in `value` are not exact.
  return Object.entries(fact.display)
    .map(([k, v]) => `${k}: ${v}`)
    .join(', ')
}
</script>

<template>
  <div class="diag-page">
    <AppHeader>
      <template #actions>
        <BaseButton v-if="collecting" variant="secondary" size="sm" @click="cancel">Cancel</BaseButton>
        <BaseButton variant="primary" icon="refresh" size="sm" :loading="running" @click="collect">
          Collect evidence
        </BaseButton>
      </template>
    </AppHeader>

    <ResultsBanner
      v-if="feedback"
      :variant="feedback.type"
      :title="feedback.title"
      :description="feedback.message"
      class="diag-banner"
      @dismiss="feedback = null"
    />

    <BaseCard variant="glass" class="diag-banner">
      <p class="note">
        Read-only. This view lists what Windows recorded in its own logs and states. It changes nothing on this PC.
      </p>
    </BaseCard>

    <BaseCard v-if="report" variant="glass" class="diag-banner">
      <h3 class="section-title">Sources</h3>
      <p v-if="skippedAdminCount > 0" class="note">
        {{ skippedAdminCount }} sources skipped (requires administrator)
      </p>
      <ul class="probe-list">
        <li v-for="p in report.probes" :key="p.probeId">
          <span>{{ probeTitle(p.probeId) }}</span>
          <BaseBadge :variant="STATUS_VARIANTS[p.status]">{{ STATUS_LABELS[p.status] }}</BaseBadge>
          <span class="muted">{{ p.factsNew }} new, {{ p.factsSeen }} seen</span>
          <span v-for="(w, i) in p.warnings" :key="i" class="muted">{{ w.replace(/_/g, ' ') }}</span>
        </li>
      </ul>
    </BaseCard>

    <EmptyState
      v-if="!hasLoaded"
      icon="search"
      title="No evidence collected yet"
      description="Select Collect evidence to read recent records from Windows logs. Nothing is collected until you ask."
      compact
    />
    <EmptyState
      v-else-if="facts.length === 0 && !filterActive"
      icon="inbox"
      title="No records in the last 30 days"
      description="No matching records were observed in the selected window."
      compact
    />

    <template v-else>
      <div class="filters">
        <label>
          Kind
          <select v-model="kindFilter" aria-label="Filter by kind" @focus="ensureKinds">
            <option value="">All kinds</option>
            <option v-for="k in kinds" :key="k.id" :value="k.id">{{ k.title }}</option>
          </select>
        </label>
        <label>
          Subject
          <select v-model="subjectKindFilter" aria-label="Filter by subject kind">
            <option value="">All subjects</option>
            <option v-for="s in SUBJECT_KINDS" :key="s" :value="s">{{ s }}</option>
          </select>
        </label>
      </div>

      <EmptyState
        v-if="facts.length === 0"
        icon="inbox"
        title="No records match this filter"
        description="No recorded evidence in the last 30 days matches the selected kind and subject."
        compact
      />

      <div v-else class="timeline">
        <div class="days">
          <section v-for="group in days" :key="group.day" class="day">
            <h3 class="section-title">{{ group.day }}</h3>
            <button
              v-for="{ fact, count } in group.rows"
              :key="fact.id"
              type="button"
              class="fact-row"
              :class="{ active: selected?.id === fact.id }"
              @click="selected = fact"
            >
              <span class="muted">{{ timeOf(fact) }}</span>
              <strong>{{ fact.title }}</strong>
              <BaseBadge v-if="count > 1" variant="default">x{{ count }}</BaseBadge>
              <span class="muted">{{ fact.subject.kind }}: {{ fact.subject.key }}</span>
              <span v-if="describeValue(fact)" class="muted">{{ describeValue(fact) }}</span>
            </button>
          </section>
          <BaseButton v-if="nextCursor" variant="secondary" size="sm" :loading="loadingMore" @click="loadMore">
            Load more
          </BaseButton>
        </div>

        <BaseCard v-if="selected" variant="glass" class="detail">
          <h3 class="section-title">{{ selected.title }}</h3>
          <p class="muted">Observed {{ new Date(selected.observedAt).toLocaleString() }}</p>
          <p>{{ describeValue(selected) }}</p>
          <p class="muted">Confidence: {{ selected.confidence }}</p>
          <dl v-if="selected.sourceRef.type === 'event'" class="source">
            <dt>Provider</dt><dd>{{ selected.sourceRef.provider }}</dd>
            <dt>Event id</dt><dd>{{ selected.sourceRef.eventId }}</dd>
            <dt>Record id</dt><dd>{{ String(selected.sourceRef.recordId) }}</dd>
          </dl>
        </BaseCard>
      </div>
    </template>
  </div>
</template>

<style scoped>
.diag-page { width: 100%; min-width: 0; }
.diag-banner { margin-bottom: var(--space-5); }
.note, .muted { color: var(--text-muted); font-size: var(--text-sm); }
.section-title { margin: 0 0 var(--space-2); font-size: var(--text-sm); }
.probe-list { list-style: none; margin: 0; padding: 0; display: grid; gap: var(--space-2); }
.probe-list li { display: flex; flex-wrap: wrap; align-items: center; gap: var(--space-3); }
.filters { display: flex; gap: var(--space-4); margin-bottom: var(--space-4); }
.filters label { display: grid; gap: var(--space-1); font-size: var(--text-xs); color: var(--text-muted); }
.timeline { display: grid; grid-template-columns: minmax(0, 2fr) minmax(0, 1fr); gap: var(--space-5); align-items: start; }
.day { margin-bottom: var(--space-4); }
.fact-row {
  display: flex; flex-wrap: wrap; gap: var(--space-3); width: 100%; text-align: left;
  padding: var(--space-2) var(--space-3); background: transparent; border: 0;
  border-bottom: 1px solid var(--border-subtle, transparent); color: inherit; cursor: pointer;
}
.fact-row.active { background: var(--bg-hover, rgba(127, 127, 127, 0.12)); }
.source { display: grid; grid-template-columns: auto 1fr; gap: var(--space-1) var(--space-3); margin: 0; }
.source dt { color: var(--text-muted); }
.source dd { margin: 0; }
</style>
