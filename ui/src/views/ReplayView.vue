<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue'
import { useStorage } from '@vueuse/core'
import { useViewKeys } from '@/composables/useViewKeys'
import { ChevronLeft, ChevronRight, History, Pause, Play, Plus, Rewind, Save, SkipForward, Square, X } from '@lucide/vue'
import { useSourcesStore } from '@/stores/sources'
import { usePlayoutStore } from '@/stores/playout'
import { useReplayStore } from '@/stores/replay'
import { clockTimeFine } from '@/lib/format'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { ToggleGroup, ToggleGroupItem } from '@/components/ui/toggle-group'
import PageHeader from '@/components/common/PageHeader.vue'
import ChannelList from '@/components/playback/ChannelList.vue'
import ChannelPane from '@/components/playback/ChannelPane.vue'
import ChannelSheet from '@/components/playback/ChannelSheet.vue'
import ProgramMonitor from '@/components/playback/ProgramMonitor.vue'
import Readout from '@/components/playback/Readout.vue'
import { useChannelChoice } from '@/composables/useChannelChoice'
import AngleList from '@/components/replay/AngleList.vue'
import AngleLive from '@/components/replay/AngleLive.vue'
import BuffersDialog from '@/components/replay/BuffersDialog.vue'
import ReplayTimeline from '@/components/replay/ReplayTimeline.vue'
import BehindLive from '@/components/replay/BehindLive.vue'
import ClipList from '@/components/replay/ClipList.vue'
import { SPEEDS, useReplayControl } from '@/components/replay/useReplayControl'

const sources = useSourcesStore()
const playout = usePlayoutStore()
const replay = useReplayStore()

const { channelKey, channel, choice: channelChoice } = useChannelChoice('cr.replay.channel')

/** The channel sheet: `'new'`, the channel being edited, or closed. */
const sheet = ref<'new' | { nodeId: string; id: string } | null>(null)
function editChannel(key: string) {
  const c = playout.channels.find((c) => c.key === key)
  if (c) sheet.value = { nodeId: c.node_id, id: c.id }
}
watch(
  channel,
  (c) => {
    if (c) playout.loadStatus(c.node_id, c.id).catch(() => {})
    if (c) replay.loadClips(c.node_id).catch(() => {})
  },
  { immediate: true },
)

/** Saved clips on the channel's node: they play on its channels. */
const clips = computed(() => (channel.value ? (replay.clips.get(channel.value.node_id) ?? []) : []))

/** Sources with a buffer, in source order. A buffer plays on its own node's channels. */
const angles = computed(() =>
  sources.sources
    .filter((s) => replay.buffers.has(s.key))
    .map((s) => ({ source: s, buffer: replay.buffers.get(s.key)! })),
)
/** The angles that play on the channel: number keys 1–9 pick from these. */
const usableAngles = computed(() =>
  angles.value.filter((a) => !!channel.value && a.buffer.node_id === channel.value.node_id),
)
const angleKey = useStorage('cr.replay.angle', '')
/** The angle a replay on the channel shows, if one does. */
const onAirKey = computed(() => {
  const c = channel.value
  const id = c ? playout.status.get(c.key)?.clip?.replay_source_id : null
  return c && id ? `${c.node_id}/${id}` : null
})
/** The chosen angle; failing that (gone, or on another node), the one on air, else the first. */
const angle = computed(
  () =>
    usableAngles.value.find((a) => a.source.key === angleKey.value) ??
    usableAngles.value.find((a) => a.source.key === onAirKey.value) ??
    usableAngles.value[0] ??
    null,
)

// Loaded once: then `replay.buffers` events keep it, and the store reloads on reconnect.
onMounted(() => replay.loadAll())

const rate = useStorage('cr.replay.rate', 0.5)
const lastSecs = useStorage('cr.replay.last', 8)
/** Seconds the strip reaches back; 0 for the whole buffer (storing null would drop the key, back to the default). */
const windowSecs = useStorage<number>('cr.replay.window', 30)
const windowChoice = computed({
  get: () => (windowSecs.value > 0 ? String(windowSecs.value) : 'all'),
  // Clicking the chosen item again unselects it: keep the choice.
  set: (v: string | undefined) => {
    if (v) windowSecs.value = v === 'all' ? 0 : Number(v)
  },
})
const buffersOpen = ref(false)

const ctl = useReplayControl({ channel, angles, usableAngles, angle, angleKey, clips, rate, lastSecs })
const { status, showing, playing, inUs, outUs, reverse } = ctl

/** The time of day a node clock time shows, from the buffer's UTC mapping. */
function timeOfDay(us: number | null) {
  const offset = angle.value?.buffer.utc_offset_us
  if (us === null || offset == null) return '–'
  return clockTimeFine(new Date((us + offset) / 1000), 2)
}

/**
 * The page's keys, in the order the help lists them. `shift` set means the binding needs
 * Shift held (true) or not (false); unset, Shift doesn't matter.
 */
const KEYS: { keys: string[]; show: string[]; help: string; shift?: boolean; prevent?: boolean; run: (key: string) => void }[] = [
  { keys: ['r'], show: ['R'], help: 'Replay the last few seconds', run: () => ctl.replayLast() },
  {
    keys: ['1', '2', '3', '4', '5', '6', '7', '8', '9'],
    show: ['1', '…', '9'],
    help: 'Switch angle, at the same moment',
    run: (key) => {
      const a = usableAngles.value[Number(key) - 1]
      if (a) ctl.selectAngle(a.source)
    },
  },
  { keys: [' '], show: ['Space'], help: 'Play / pause', prevent: true, run: () => ctl.playPause() },
  {
    keys: ['arrowleft', 'arrowright'],
    show: ['←', '→'],
    help: 'Step a frame back / forward',
    prevent: true,
    run: (key) => ctl.step(key === 'arrowleft' ? -1 : 1),
  },
  {
    keys: ['j', 'k', 'l'],
    show: ['J', 'K', 'L'],
    help: 'Play backwards / pause / play forwards',
    run: (key) => {
      if (key === 'k') return ctl.pause()
      ctl.setReverse(key === 'j')
      ctl.play()
    },
  },
  {
    keys: ['arrowup', 'arrowdown'],
    show: ['↑', '↓'],
    help: 'Faster / slower',
    prevent: true,
    run: (key) => ctl.nudgeRate(key === 'arrowup' ? 1 : -1),
  },
  { keys: ['i', 'o'], show: ['I', 'O'], help: 'Mark in / out at the frame shown', run: (key) => ctl.mark(key === 'i' ? 'in' : 'out') },
  { keys: ['end'], show: ['End'], help: 'Jump to live: play from the newest frame at 100%', prevent: true, run: () => ctl.goLive() },
  { keys: ['enter'], show: ['Enter'], help: 'Play from in to out', prevent: true, run: () => ctl.playMarked() },
  { keys: ['s'], show: ['S'], help: 'Save in → out as a clip', shift: false, run: () => ctl.saveMarked(false) },
  { keys: ['s'], show: ['Shift', 'S'], help: 'Save in → out on every angle, as one clip', shift: true, run: () => ctl.saveMarked(true) },
  { keys: ['escape'], show: ['Esc'], help: 'Stop (back to black)', run: () => ctl.stop() },
]
const SHORTCUTS = KEYS.map((b): [string[], string] => [b.show, b.help])

useViewKeys((e) => {
  const key = e.key.toLowerCase()
  const binding = KEYS.find((b) => b.keys.includes(key) && (b.shift === undefined || b.shift === e.shiftKey))
  if (!binding) return
  if (binding.prevent) e.preventDefault()
  binding.run(key)
}, { alsoIgnore: '[role="listbox"]' })

onMounted(() => sources.ensureLoaded())
</script>

<template>
  <div class="h-full flex flex-col min-h-0">
    <PageHeader title="Replay" :count="angles.length" :shortcuts="SHORTCUTS" />

    <div v-if="!playout.channels.length" class="flex-1 grid place-items-center p-8">
      <div class="max-w-sm text-center text-sm text-muted-foreground flex flex-col items-center gap-3">
        <p>Replays play out on a playout channel, the same channels Playback runs. Add one to start.</p>
        <Button size="sm" class="gap-1.5" @click="sheet = 'new'">
          <Plus class="size-3.5" /> Add a playout channel
        </Button>
      </div>
    </div>

    <div v-else class="flex-1 min-h-0 flex">
      <ChannelList v-model:selected="channelChoice" @add="sheet = 'new'" />

      <ChannelPane v-if="channel" :channel="channel" @settings="editChannel(channel.key)">
        <div class="grid grid-cols-[2fr_1fr] gap-3 items-start">
          <ProgramMonitor :source="channel" :status="status" />
          <AngleLive v-if="angle" :angle="angle" />
        </div>

        <div
          v-if="status?.error"
          class="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          {{ status.error }}
        </div>

        <section class="flex flex-col gap-2">
          <!-- The same order as Playback's transport: play, stop, then where to go next. -->
          <div class="flex items-center gap-2">
            <Button
              v-if="!playing"
              size="sm"
              class="h-8 w-24 gap-1.5"
              :disabled="!angle"
              :title="showing ? 'Play from the frame shown (Space)' : 'Replay the last few seconds (Space)'"
              @click="ctl.play"
            >
              <component :is="rate < 0 ? Rewind : Play" class="size-3.5 fill-current" /> Play
            </Button>
            <Button v-else size="sm" variant="secondary" class="h-8 w-24 gap-1.5" title="Pause (Space)" @click="ctl.pause">
              <Pause class="size-3.5 fill-current" /> Pause
            </Button>
            <Button size="sm" variant="outline" class="h-8 gap-1.5" :disabled="!status?.clip" title="Stop: back to black (Esc)" @click="ctl.stop">
              <Square class="size-3 fill-current" /> Stop
            </Button>
            <Button
              size="sm"
              variant="outline"
              class="h-8 gap-1.5"
              :disabled="!angle"
              title="Jump to live: play from the newest frame at 100% (End)"
              @click="ctl.goLive"
            >
              <SkipForward class="size-3.5 fill-current" /> Live
            </Button>
            <div class="w-px h-6 bg-border mx-1" />
            <Button size="icon" variant="outline" class="size-8" :disabled="!showing" title="Step back a frame (←)" aria-label="Step back a frame" @click="ctl.step(-1)">
              <ChevronLeft class="size-4" />
            </Button>
            <Button size="icon" variant="outline" class="size-8" :disabled="!showing" title="Step forward a frame (→)" aria-label="Step forward a frame" @click="ctl.step(1)">
              <ChevronRight class="size-4" />
            </Button>

            <div class="flex-1" />

            <div class="flex items-baseline gap-4">
              <Readout label="Showing">{{ timeOfDay(showing?.us ?? null) }}</Readout>
              <Readout label="Behind live">
                <BehindLive
                  :buffer="angle?.buffer ?? null"
                  :showing-us="showing?.us ?? null"
                  :playing-rate="playing ? (showing?.rate ?? null) : null"
                />
              </Readout>
            </div>
          </div>

          <ReplayTimeline
            v-if="angle"
            :buffer="angle.buffer"
            :window-secs="windowSecs > 0 ? windowSecs : null"
            :playhead-us="showing?.us ?? null"
            :playhead-other="!!showing && showing.key !== angle.source.key"
            :playing="playing && !!showing"
            :rate="showing?.rate ?? 1"
            :in-us="inUs"
            :out-us="outUs"
            @pick="ctl.pick"
          />

          <div class="flex flex-wrap items-center gap-2 text-xs">
            <Button size="sm" variant="outline" class="h-7 gap-1.5 text-xs" :disabled="!angle" title="Replay the last few seconds (R)" @click="ctl.replayLast">
              <History class="size-3.5" /> Last
            </Button>
            <Input v-model.number="lastSecs" type="number" min="1" class="h-7 w-14 text-xs num" aria-label="Seconds to replay" />
            <span class="text-muted-foreground">s</span>
            <div class="w-px h-5 bg-border mx-1" />
            <Button
              size="sm"
              :variant="reverse ? 'default' : 'outline'"
              class="h-7 gap-1.5 text-xs"
              :aria-pressed="reverse"
              title="Play backwards (J backwards, L forwards)"
              @click="ctl.setReverse(!reverse)"
            >
              <Rewind class="size-3.5" /> Reverse
            </Button>
            <ToggleGroup
              :model-value="String(Math.abs(rate))"
              type="single"
              variant="segmented"
              aria-label="Speed"
              @update:model-value="(v) => v && ctl.setRate((reverse ? -1 : 1) * Number(v))"
            >
              <ToggleGroupItem v-for="s in SPEEDS" :key="s" :value="String(s)" class="h-7 px-2 text-xs" :title="'↑ faster, ↓ slower'">
                {{ Math.round(s * 100) }}%
              </ToggleGroupItem>
            </ToggleGroup>
            <div class="flex-1" />
            <span class="text-muted-foreground">Show</span>
            <ToggleGroup v-model="windowChoice" type="single" variant="segmented" aria-label="Timeline span">
              <ToggleGroupItem value="30" class="h-7 px-2 text-xs">30 s</ToggleGroupItem>
              <ToggleGroupItem value="120" class="h-7 px-2 text-xs">2 min</ToggleGroupItem>
              <ToggleGroupItem value="all" class="h-7 px-2 text-xs">All</ToggleGroupItem>
            </ToggleGroup>
          </div>

          <div class="flex flex-wrap items-center gap-2 text-xs">
            <Button size="sm" variant="outline" class="h-7 text-xs" :disabled="!showing" title="Mark in at the frame shown (I)" @click="ctl.mark('in')">
              Mark in
            </Button>
            <span class="num w-24">{{ inUs === null ? 'In –' : `In ${timeOfDay(inUs)}` }}</span>
            <Button size="sm" variant="outline" class="h-7 text-xs" :disabled="!showing" title="Mark out at the frame shown (O)" @click="ctl.mark('out')">
              Mark out
            </Button>
            <span class="num w-24">{{ outUs === null ? 'Out –' : `Out ${timeOfDay(outUs)}` }}</span>
            <Button
              size="sm"
              class="h-7 text-xs gap-1.5"
              :disabled="inUs === null"
              title="Play from in to out at the chosen speed (Enter)"
              @click="ctl.playMarked"
            >
              <Play class="size-3 fill-current" /> Play in → out
            </Button>
            <Button
              size="sm"
              variant="outline"
              class="h-7 text-xs gap-1.5"
              :disabled="inUs === null || outUs === null || outUs <= inUs"
              title="Save in → out as a clip (S; Shift+S on every angle)"
              @click="ctl.saveMarked(false)"
            >
              <Save class="size-3" /> Save clip
            </Button>
            <Button
              v-if="inUs !== null || outUs !== null"
              size="icon"
              variant="ghost"
              class="size-7"
              title="Clear the marks"
              aria-label="Clear the marks"
              @click="ctl.clearMarks"
            >
              <X class="size-3.5" />
            </Button>
          </div>
        </section>

        <ClipList
          :clips="clips"
          :on-air-id="status?.clip?.replay_clip_id ?? null"
          :angle-source-id="angle?.source.id ?? null"
          @cue="ctl.cueClip"
          @play="ctl.playClip"
        />
      </ChannelPane>

      <AngleList
        :angles="angles"
        :usable-angles="usableAngles"
        :selected-key="angle?.source.key ?? null"
        :showing-key="showing?.key ?? null"
        @select="ctl.selectAngle"
        @buffers="buffersOpen = true"
      />
    </div>
  </div>

  <BuffersDialog v-if="buffersOpen" @close="buffersOpen = false" />
  <ChannelSheet
    v-if="sheet"
    :editing="sheet === 'new' ? null : sheet"
    @close="sheet = null"
    @saved="(key) => (channelKey = key)"
  />
</template>
