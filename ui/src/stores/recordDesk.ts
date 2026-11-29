import { defineStore } from 'pinia'
import { computed, ref } from 'vue'
import { useStorage } from '@vueuse/core'
import { toast } from 'vue-sonner'
import { nodeApi } from '@/composables/useApi'
import { useSelection } from '@/composables/useSelection'
import { formatTimeLeft, plural } from '@/lib/format'
import { pressTime } from '@/lib/markers'
import { notifyError, notifyWarn } from '@/lib/notify'
import { LOW_TIME_SECS, capacityWarningText, useCapacityStore } from '@/stores/capacity'
import { useLayoutStore } from '@/stores/layout'
import { useNodesStore } from '@/stores/nodes'
import { blankLeg, usePresetsStore } from '@/stores/presets'
import { useRecordingsStore } from '@/stores/recordings'
import { useSourcesStore, type Source } from '@/stores/sources'
import type { ClockTimeDto } from '@/types/generated/ClockTimeDto'
import type { RecordingSessionDto } from '@/types/generated/RecordingSessionDto'

export type StateFilter = 'all' | 'live' | 'idle'

/** Something to tell the operator about recordings they're starting. */
interface Warning {
  nodeId: string
  text: string
}

/** Record workspace state: selection, focus, info popover, per-feed presets and multiview filters. */
export const useRecordDeskStore = defineStore('recordDesk', () => {
  const sources = useSourcesStore()
  const recordings = useRecordingsStore()
  const presets = usePresetsStore()
  const capacity = useCapacityStore()
  const nodes = useNodesStore()
  const layout = useLayoutStore()

  const query = ref('')
  const nodeFilter = ref<string>('all')
  const typeFilter = ref<string>('all')
  const stateFilter = ref<StateFilter>('all')

  const isLive = (s: Source) => !!recordings.activeForSource(s.node_id, s.id)

  /** Every source, in the layout's order. */
  const ordered = computed(() => layout.sorted(sources.sources))

  const visible = computed(() => {
    const q = query.value.trim().toLowerCase()
    return ordered.value.filter(
      (s) =>
        (nodeFilter.value === 'all' || s.node_id === nodeFilter.value) &&
        (typeFilter.value === 'all' || s.source_type === typeFilter.value) &&
        (stateFilter.value === 'all' || (stateFilter.value === 'live') === isLive(s)) &&
        (!q || s.display_name.toLowerCase().includes(q) || s.id.toLowerCase().includes(q)),
    )
  })

  const filtered = computed(
    () =>
      !!query.value.trim() ||
      nodeFilter.value !== 'all' ||
      typeFilter.value !== 'all' ||
      stateFilter.value !== 'all',
  )

  function clearFilters() {
    query.value = ''
    nodeFilter.value = typeFilter.value = 'all'
    stateFilter.value = 'all'
  }

  /** Selected source keys; `focusedKey` (the last tile clicked) is also what the I key opens. */
  const { selected, focusedKey, select, selectRange, selectAll, clearSelection, deselect } = useSelection(() =>
    visible.value.map((s) => s.key),
  )
  /** The tile whose info popover is open, if any. */
  const infoKey = ref<string | null>(null)
  /** The tile whose tags popover is open, if any. */
  const tagsKey = ref<string | null>(null)

  /** What a tile's tags popover edits: the selection when the tile is part of it, else the tile. */
  function tagScope(key: string): string[] {
    return selected.value.has(key) && selected.value.size > 1 ? [...selected.value] : [key]
  }

  /** Shown feeds with this tag, in order. Tags select feeds and never hide them. */
  function taggedKeys(tag: string) {
    return visible.value.filter((s) => layout.hasTag(s.key, tag)).map((s) => s.key)
  }

  /** Select every shown feed with this tag; `add` keeps the current selection too. */
  function selectTag(tag: string, add = false) {
    const keys = taggedKeys(tag)
    if (!keys.length) return
    selectAll(add ? [...new Set([...selected.value, ...keys])] : keys)
  }

  /** A tag chip: selects its feeds, or deselects them when they're all selected already. */
  function toggleTag(tag: string, add = false) {
    const keys = taggedKeys(tag)
    if (keys.length && keys.every((k) => selected.value.has(k))) deselect(keys)
    else selectTag(tag, add)
  }

  const selectedSources = computed(() => sources.sources.filter((s) => selected.value.has(s.key)))

  /** Preset id per source key; a feed with none records with the default preset. */
  const presetFor = useStorage<Record<string, string>>('cr.record.presets', {})

  function presetIdOf(key: string) {
    const id = presetFor.value[key]
    // A deleted preset falls back to the default visibly.
    return id && presets.presets.some((p) => p.id === id) ? id : (presets.defaultId ?? 'default')
  }

  function setPreset(key: string, id: string) {
    presetFor.value = { ...presetFor.value, [key]: id }
  }

  /** Set the preset for several feeds at once (used for their next recording). */
  function setPresetMany(keys: string[], id: string) {
    const next = { ...presetFor.value }
    for (const k of keys) next[k] = id
    presetFor.value = next
  }

  const MIXED = '__mixed'

  /** What the toolbar's preset picker and Record/Stop act on: the selection, or every visible feed when nothing is selected. */
  const scope = computed(() => (selected.value.size ? selectedSources.value : visible.value))

  /** The scope's shared preset id, or `MIXED` when they differ. */
  const scopePresetId = computed(() => {
    const ids = new Set(scope.value.map((s) => presetIdOf(s.key)))
    return ids.size === 1 ? [...ids][0]! : MIXED
  })

  /** Preset options for the scope's picker, with a "Mixed" entry when they differ. */
  const scopePresetOptions = computed(() =>
    scopePresetId.value === MIXED
      ? [{ value: MIXED, label: 'Mixed presets' }, ...presetOptions.value]
      : presetOptions.value,
  )

  function setScopePreset(id: string) {
    if (id !== MIXED) setPresetMany(scope.value.map((s) => s.key), id)
  }

  const presetOptions = computed(() => presets.options)

  const busy = ref(new Set<string>())
  /** How far ahead a synchronized start is set. */
  const SYNC_LEAD_US = 1_500_000

  async function start(s: Source, startAt: ClockTimeDto | null = null) {
    const preset = presets.presets.find((p) => p.id === presetIdOf(s.key)) ?? null
    return recordings.start(s.node_id, s.id, preset, startAt)
  }

  /** A shared-clock start far enough ahead for every node to build its legs; `null` if the clock can't be read. */
  async function syncedStartTime(): Promise<ClockTimeDto | null> {
    const selfId = nodes.self?.node_id
    if (!selfId) return null
    const now = await nodeApi(selfId)<ClockTimeDto>('/clock/now').catch(() => null)
    return now && { ...now, time_us: now.time_us + SYNC_LEAD_US }
  }

  /** Feeds whose tiles show they were just marked. */
  const flashed = ref(new Set<string>())
  /** The press whose note is being edited, from the toast's Add note. */
  const notePress = ref<string | null>(null)

  /**
   * Mark the recordings of `list` (those recording) at a keypress, `pressedAt`
   * from `performance.now()`, all with one press id. The shared clock is read
   * from the controller this UI talks to and stepped back to the keypress.
   */
  async function mark(list: Source[], pressedAt: number) {
    const targets = list.flatMap((s) => {
      const session = recordings.activeForSource(s.node_id, s.id)
      return session ? [{ source: s, session }] : []
    })
    if (!targets.length) {
      toast.error('Nothing to mark', { description: 'Markers go on recordings in progress.' })
      return
    }
    const selfId = nodes.self?.node_id
    let at: ClockTimeDto | null = null
    if (selfId) {
      const sent = performance.now()
      const now = await nodeApi(selfId)<ClockTimeDto>('/clock/now').catch(() => null)
      if (now) at = pressTime(now, pressedAt, sent, performance.now())
    }
    const pressId = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`
    const results = await recordings.mark(
      targets.map((t) => t.session),
      { press_id: pressId, at },
    )
    const marked = targets.filter((_, i) => results[i]!.status === 'fulfilled')
    const failed = results.flatMap((r, i) => (r.status === 'rejected' ? [{ target: targets[i]!, reason: r.reason }] : []))
    for (const f of failed) {
      notifyError(`Couldn't mark ${f.target.source.display_name}`, f.reason, f.target.source.node_id)
    }
    if (!marked.length) return

    flashed.value = new Set([...flashed.value, ...marked.map((t) => t.source.key)])
    setTimeout(() => {
      const next = new Set(flashed.value)
      for (const t of marked) next.delete(t.source.key)
      flashed.value = next
    }, 1200)

    const timecode = recordings.pressMarkers(pressId).find((m) => m.marker.timecode)?.marker.timecode
    toast.success(marked.length === 1 ? `Marked ${marked[0]!.source.display_name}` : `Marked ${plural(marked.length, 'recording')}`, {
      description: timecode ?? undefined,
      // Long enough to reach for Add note mid-shoot.
      duration: 8000,
      action: { label: 'Add note', onClick: () => (notePress.value = pressId) },
    })
  }

  async function stop(s: Source) {
    const session = recordings.activeForSource(s.node_id, s.id)
    if (session) await recordings.stop(s.node_id, session.id)
  }

  /**
   * Nodes near or past benchmarked capacity, volumes filling within the hour. Run
   * before starting so new recordings aren't counted twice; a failed check warns of nothing.
   */
  async function capacityWarnings(list: Source[]): Promise<Warning[]> {
    const groups = new Map<string, { nodeId: string; presetId: string; sourceIds: string[] }>()
    for (const s of list) {
      const presetId = presetIdOf(s.key)
      const key = `${s.node_id}\n${presetId}`
      const group = groups.get(key) ?? { nodeId: s.node_id, presetId, sourceIds: [] }
      group.sourceIds.push(s.id)
      groups.set(key, group)
    }
    const checks = await Promise.all(
      [...groups.values()].map(async (g) => {
        const preset = presets.presets.find((p) => p.id === g.presetId)
        const outputs = preset ? preset.outputs : [blankLeg()]
        return { ...g, check: await capacity.check(g.nodeId, outputs, g.sourceIds).catch(() => null) }
      }),
    )

    const warnings: Warning[] = []
    const perNode = new Map<string, { before: number; added: number }>()
    const lowest = new Map<string, { nodeId: string; mount: string; secs: number }>()
    for (const { nodeId, check } of checks) {
      if (!check) continue
      // Groups for one node each start from the same load, so add their increases.
      const n = perNode.get(nodeId) ?? { before: check.load_before, added: 0 }
      n.added += check.load_after - check.load_before
      perNode.set(nodeId, n)
      for (const v of check.volumes) {
        const key = `${nodeId}\n${v.mount_point}`
        if (v.seconds_left != null && v.seconds_left < (lowest.get(key)?.secs ?? Infinity)) {
          lowest.set(key, { nodeId, mount: v.mount_point, secs: v.seconds_left })
        }
      }
    }
    for (const [nodeId, { before, added }] of perNode) {
      const text = capacityWarningText(nodes.nameOf(nodeId), before + added)
      if (text) warnings.push({ nodeId, text })
    }
    for (const { nodeId, mount, secs } of lowest.values()) {
      if (secs < LOW_TIME_SECS) {
        warnings.push({ nodeId, text: `${mount} on ${nodes.nameOf(nodeId)} fills in about ${formatTimeLeft(secs)} at this rate.` })
      }
    }
    return warnings
  }

  function showWarnings(warnings: Warning[]) {
    for (const w of warnings) notifyWarn(w.text, w.nodeId)
  }

  /** Start or stop one source; failures go to a toast and the event log. */
  async function toggle(s: Source) {
    if (busy.value.has(s.key)) return
    const live = isLive(s)
    busy.value = new Set(busy.value).add(s.key)
    try {
      if (live) {
        await stop(s)
      } else {
        const warnings = await capacityWarnings([s])
        await start(s)
        showWarnings(warnings)
      }
    } catch (e) {
      notifyError(`${live ? 'Stop' : 'Record'} failed: ${s.display_name}`, e, s.node_id)
    } finally {
      const next = new Set(busy.value)
      next.delete(s.key)
      busy.value = next
    }
  }

  /** Report feeds that started together but couldn't wait for the shared start time. */
  function warnUnaligned(targets: Source[], results: PromiseSettledResult<RecordingSessionDto | void>[]) {
    const unaligned = targets.filter((_, i) => {
      const r = results[i]!
      return r.status === 'fulfilled' && r.value && r.value.clock?.start_at_us == null
    })
    if (!unaligned.length) return
    const names = unaligned.map((s) => `${s.display_name} (${nodes.nameOf(s.node_id)})`).join(', ')
    const text = `Not lined up with the others: ${names}. ${unaligned.length === 1 ? "Its node isn't" : "Their nodes aren't"} on the shared clock, so ${unaligned.length === 1 ? 'it' : 'they'} started on arrival.`
    notifyWarn(text)
  }

  /** Start (or stop) several at once; reports one summary toast plus a log entry per failure. */
  async function bulk(action: 'start' | 'stop', list: Source[]) {
    const targets = list.filter((s) => (action === 'start' ? !isLive(s) : isLive(s)))
    if (!targets.length) return
    const warnings = action === 'start' ? await capacityWarnings(targets) : []
    const startAt = action === 'start' && targets.length > 1 ? await syncedStartTime() : null
    const results = await Promise.allSettled(targets.map((s) => (action === 'start' ? start(s, startAt) : stop(s))))
    let failed = 0
    results.forEach((r, i) => {
      if (r.status === 'rejected') {
        failed++
        const s = targets[i]!
        notifyError(`${action === 'start' ? 'Record' : 'Stop'} failed: ${s.display_name}`, r.reason, s.node_id)
      }
    })
    const ok = targets.length - failed
    if (ok) toast.success(`${action === 'start' ? 'Recording' : 'Stopped'} ${plural(ok, 'feed')}`)
    if (ok) showWarnings(warnings)
    if (startAt) warnUnaligned(targets, results)
  }

  return {
    query,
    nodeFilter,
    typeFilter,
    stateFilter,
    ordered,
    visible,
    filtered,
    clearFilters,
    selected,
    focusedKey,
    infoKey,
    tagsKey,
    tagScope,
    taggedKeys,
    selectTag,
    toggleTag,
    select,
    selectRange,
    selectAll,
    clearSelection,
    presetIdOf,
    setPreset,
    setPresetMany,
    presetOptions,
    scope,
    scopePresetId,
    scopePresetOptions,
    setScopePreset,
    busy,
    isLive,
    toggle,
    bulk,
    mark,
    flashed,
    notePress,
  }
})
