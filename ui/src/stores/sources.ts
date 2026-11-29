import { defineStore } from 'pinia'
import { computed, ref, shallowReactive } from 'vue'
import { toast } from 'vue-sonner'
import { plural } from '@/lib/format'
import { notifyError } from '@/lib/notify'
import { nodeApi, sourceKey } from '@/composables/useApi'
import { useNodesStore } from '@/stores/nodes'
import { nodeLoadErrors } from '@/lib/loadState'
import type { ChannelLevelDto } from '@/types/generated/ChannelLevelDto'
import type { ConfiguredSourceDto } from '@/types/generated/ConfiguredSourceDto'
import type { ConfiguredSourceRequest } from '@/types/generated/ConfiguredSourceRequest'
import type { DecklinkProfile } from '@/types/generated/DecklinkProfile'
import type { DecklinkStatusDto } from '@/types/generated/DecklinkStatusDto'
import type { DeviceDto } from '@/types/generated/DeviceDto'
import type { DisplayDto } from '@/types/generated/DisplayDto'
import type { DirListingDto } from '@/types/generated/DirListingDto'
import type { SourceCapabilitiesDto } from '@/types/generated/SourceCapabilitiesDto'
import type { SourceDto } from '@/types/generated/SourceDto'
import type { SourceType } from '@/types/generated/SourceType'
import type { ThumbnailVisibilityRequest } from '@/types/generated/ThumbnailVisibilityRequest'

/** A node's source tagged with the node it lives on (`id` is only unique per node). */
export type Source = SourceDto & {
  node_id: string
  /** `${node_id}/${id}` — unique across nodes. */
  key: string
}

// Audio levels updated up to ~10fps, a source only when its levels move —
// shallow to avoid deep reactivity overhead. Keyed by sourceKey(node_id, source_id).
export const audioLevels = shallowReactive(new Map<string, ChannelLevelDto[]>())

/** Source types a node is configured with, rather than discovering them. */
export type ConfiguredKind = Exclude<SourceType, 'ndi'>
export const CONFIGURED_TYPES: readonly SourceType[] = ['test', 'file', 'stream', 'device', 'decklink', 'whip', 'channel']

/** The parts of a source that `feed.status` sends when they change. */
type FeedStatus = Pick<SourceDto, 'timecode' | 'error' | 'link' | 'ltc' | 'capabilities'>

function sameCapabilities(a: SourceCapabilitiesDto | null, b: SourceCapabilitiesDto) {
  return (
    !!a &&
    a.max_width === b.max_width &&
    a.max_height === b.max_height &&
    a.fps_num === b.fps_num &&
    a.fps_den === b.fps_den &&
    a.audio_channels === b.audio_channels
  )
}

export const useSourcesStore = defineStore('sources', () => {
  const nodes = useNodesStore()
  const sources = ref<Source[]>([])
  const byKey = computed(() => new Map(sources.value.map((s) => [s.key, s])))

  function tag(nodeId: string, list: SourceDto[]): Source[] {
    return list.map((s) => ({ ...s, node_id: nodeId, key: sourceKey(nodeId, s.id) }))
  }

  /** Apply a `feed.status` event: the current timecode, monitor error, link and LTC state, and format. */
  function updateStatus(nodeId: string, sourceId: string, status: FeedStatus) {
    const s = byKey.value.get(sourceKey(nodeId, sourceId))
    if (!s) return
    s.timecode = status.timecode
    s.error = status.error
    s.link = status.link
    s.ltc = status.ltc
    // A fresh object each event would re-run everything that reads the format.
    if (status.capabilities && !sameCapabilities(s.capabilities, status.capabilities)) {
      s.capabilities = status.capabilities
    }
  }

  /** A source's name, or its id if it isn't one this UI knows. */
  function nameOf(nodeId: string, id: string) {
    return byKey.value.get(sourceKey(nodeId, id))?.display_name ?? id
  }

  /** Replace one node's sources, keeping the others. */
  function setForNode(nodeId: string, list: SourceDto[]) {
    sources.value = [...sources.value.filter((s) => s.node_id !== nodeId), ...tag(nodeId, list)]
  }

  /** Whether every reachable node's sources have been fetched once. */
  const loaded = ref(false)
  const failed = nodeLoadErrors()
  /** Why the list may be incomplete or stale: the node list, or some nodes' sources, failed to load. */
  const error = computed(() => nodes.error ?? failed.message('sources', nodes.nameOf))
  let pending: Promise<void> | null = null

  function loadSources() {
    const load = (async () => {
      if (nodes.nodes.length === 0) await nodes.load()
      failed.prune(nodes.reachable.map((n) => n.id))
      const results = await Promise.all(
        nodes.reachable.map(async (n) => {
          const list = await failed.track(n.id, () => nodeApi(n.id)<SourceDto[]>('/sources'))
          // A node that failed keeps the sources it had.
          return list ? tag(n.id, list) : sources.value.filter((s) => s.node_id === n.id)
        }),
      )
      sources.value = results.flat()
      loaded.value = true
    })()
    pending = load
    load.finally(() => pending === load && (pending = null)).catch(() => {})
    return load
  }

  /** Load the sources unless they're loaded or loading (App loads them at start). */
  function ensureLoaded() {
    if (loaded.value) return Promise.resolve()
    return pending ?? loadSources()
  }

  async function refreshNode(nodeId: string) {
    setForNode(nodeId, await nodeApi(nodeId)<SourceDto[]>('/sources'))
  }

  async function scan(nodeId: string) {
    setForNode(nodeId, await nodeApi(nodeId)<SourceDto[]>('/sources/scan', { method: 'POST' }))
  }

  async function scanAll() {
    await Promise.all(nodes.reachable.map((n) => scan(n.id)))
  }

  /** Scan every reachable node, toasting how it went. */
  async function scanWithToast() {
    const before = new Set(sources.value.map((s) => s.key))
    const id = toast.loading('Scanning for sources…', { id: 'scan' })
    try {
      await scanAll()
      const added = sources.value.filter((s) => !before.has(s.key)).length
      toast.success(`Scan complete — ${plural(sources.value.length, 'source')}`, {
        id,
        description: added ? `${added} new` : 'No new sources found',
      })
    } catch (e) {
      toast.dismiss(id)
      notifyError('Scan failed', e)
    }
  }

  async function configs(nodeId: string) {
    return nodeApi(nodeId)<ConfiguredSourceDto[]>('/configured-sources')
  }

  /** One configured source's stored config; null if the node no longer has it. */
  async function getConfig(nodeId: string, id: string) {
    return (await configs(nodeId)).find((c) => c.id === id) ?? null
  }

  async function createSource(nodeId: string, input: ConfiguredSourceRequest) {
    const created = await nodeApi(nodeId)<ConfiguredSourceDto>('/configured-sources', {
      method: 'POST',
      body: input,
    })
    await refreshNode(nodeId)
    return created
  }

  async function updateSource(nodeId: string, id: string, input: ConfiguredSourceRequest) {
    const updated = await nodeApi(nodeId)<ConfiguredSourceDto>(`/configured-sources/${id}`, {
      method: 'PUT',
      body: input,
    })
    await refreshNode(nodeId)
    return updated
  }

  /** Add (no `id`) or update a configured source and toast it. Returns what the node stored. */
  async function save(nodeId: string, id: string | undefined, input: ConfiguredSourceRequest) {
    const saved = id ? await updateSource(nodeId, id, input) : await createSource(nodeId, input)
    toast.success(`${id ? 'Saved' : 'Added'} ${saved.name}`)
    return saved
  }

  /** Open the desktop's screen picker on the node's own display, for a portal screen source. */
  async function chooseScreen(nodeId: string, id: string) {
    await nodeApi(nodeId)(`/configured-sources/${id}/screen`, { method: 'POST' })
    toast.info("Pick a screen in the dialog on the node's display")
    await refreshNode(nodeId)
  }

  async function deleteSource(nodeId: string, id: string) {
    await nodeApi(nodeId)(`/configured-sources/${id}`, { method: 'DELETE' })
    await refreshNode(nodeId)
  }

  /** Stop or start making `s`'s thumbnail on its node. Shown at once; put back if the node refuses. */
  async function setThumbnailHidden(s: Source, hidden: boolean) {
    const live = () => sources.value.find((o) => o.key === s.key)
    const target = live()
    if (target) target.thumbnail_hidden = hidden
    try {
      const body: ThumbnailVisibilityRequest = { hidden }
      await nodeApi(s.node_id)(`/sources/${encodeURIComponent(s.id)}/thumbnail`, { method: 'PUT', body })
    } catch (e) {
      const now = live()
      if (now) now.thumbnail_hidden = !hidden
      notifyError(`Couldn't ${hidden ? 'hide' : 'show'} the thumbnail: ${s.display_name}`, e, s.node_id)
    }
  }

  /** Other nodes on the same NDI sender as `s` (an NDI source's id is the sender's name). */
  function alsoOn(s: Source): string[] {
    if (s.source_type !== 'ndi') return []
    return sources.value.filter((o) => o.id === s.id && o.node_id !== s.node_id).map((o) => o.node_id)
  }

  /** A directory on the node (its home directory if `path` is omitted). */
  async function listFiles(nodeId: string, path?: string) {
    return nodeApi(nodeId)<DirListingDto>('/files', { query: path ? { path } : {} })
  }

  /** Capture devices and audio outputs on the node. */
  async function listDevices(nodeId: string) {
    return nodeApi(nodeId)<DeviceDto[]>('/devices')
  }

  /** The node's Decklink cards and what uses their sub-devices. */
  async function listDecklink(nodeId: string) {
    return nodeApi(nodeId)<DecklinkStatusDto>('/decklink')
  }

  /** Set how a Decklink card splits its connectors; what uses the card restarts. */
  async function setDecklinkProfile(nodeId: string, card: string, profile: DecklinkProfile) {
    return nodeApi(nodeId)<DecklinkStatusDto>(`/decklink/${encodeURIComponent(card)}/profile`, {
      method: 'PUT',
      body: { profile },
    })
  }

  /** Screens attached to the node, for display outputs. */
  async function listDisplays(nodeId: string) {
    return nodeApi(nodeId)<DisplayDto[]>('/displays')
  }

  return {
    sources,
    loaded,
    error,
    ensureLoaded,
    listDevices,
    listDisplays,
    listDecklink,
    setDecklinkProfile,
    updateStatus,
    loadSources,
    refreshNode,
    scan,
    scanAll,
    scanWithToast,
    configs,
    getConfig,
    createSource,
    updateSource,
    save,
    chooseScreen,
    deleteSource,
    setThumbnailHidden,
    listFiles,
    alsoOn,
    nameOf,
  }
})
