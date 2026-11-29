<script setup lang="ts">
import { useNodesStore } from '@/stores/nodes'
import type { Source } from '@/stores/sources'
import { History, Settings2 } from '@lucide/vue'
import { Button } from '@/components/ui/button'
import StatusDot from '@/components/common/StatusDot.vue'
import { useHeld } from './held'
import type { Angle } from './useReplayControl'

/**
 * Replay's side panel, as the media library is Playback's: every angle with a buffer, and the
 * way into buffer settings. Only angles on the channel's node are numbered (1–9) and pickable.
 */
const props = defineProps<{
  angles: Angle[]
  usableAngles: Angle[]
  selectedKey: string | null
  /** The angle on air, if a replay is showing. */
  showingKey: string | null
}>()
const emit = defineEmits<{ select: [source: Source]; buffers: [] }>()

const nodes = useNodesStore()
const number = (a: Angle) => props.usableAngles.indexOf(a) + 1

const held = useHeld()
</script>

<template>
  <aside class="w-60 shrink-0 border-l border-border flex flex-col min-h-0">
    <div class="flex items-center gap-2 px-3 h-10 border-b border-border shrink-0">
      <span class="text-xs font-semibold">Angles</span>
      <span class="num text-xs text-muted-foreground">{{ angles.length }}</span>
      <div class="flex-1" />
      <Button size="sm" variant="outline" class="h-7 gap-1.5 text-xs" @click="emit('buffers')">
        <Settings2 class="size-3.5" /> Buffers
      </Button>
    </div>
    <div v-if="!angles.length" class="p-4 text-xs text-muted-foreground flex flex-col items-start gap-3">
      <p>
        No replay buffers yet. Give a source one and its node keeps the last few minutes of it, ready to play back
        at any speed on a playout channel.
      </p>
      <Button size="sm" class="gap-1.5" @click="emit('buffers')">
        <History class="size-3.5" /> Set up replay buffers
      </Button>
    </div>
    <nav v-else class="flex-1 min-h-0 overflow-y-auto p-2 flex flex-col gap-2" aria-label="Angles">
      <button
        v-for="a in angles"
        :key="a.source.key"
        class="text-left rounded-md border p-1.5 flex flex-col gap-1"
        :class="[
          a.source.key === selectedKey ? 'border-primary ring-1 ring-primary' : 'border-border hover:bg-accent/40',
          !number(a) && 'opacity-50 cursor-not-allowed',
          showingKey === a.source.key && 'bg-success/10',
        ]"
        :disabled="!number(a)"
        :title="number(a) ? undefined : `On ${nodes.nameOf(a.buffer.node_id)}: it plays on that node's channels`"
        :aria-current="a.source.key === selectedKey || undefined"
        @click="emit('select', a.source)"
      >
        <span class="flex items-center gap-1.5 text-xs min-w-0">
          <span class="num text-[10px] rounded bg-muted px-1 text-muted-foreground shrink-0">
            {{ number(a) || '–' }}
          </span>
          <StatusDot :status="a.buffer.error ? 'error' : a.buffer.encoder ? 'ok' : 'off'" />
          <span class="font-medium truncate">{{ a.source.display_name }}</span>
          <span class="flex-1" />
          <span class="num text-[10px] text-muted-foreground shrink-0">{{ held(a.buffer) }}</span>
        </span>
        <span v-if="a.buffer.error" class="text-[11px] text-destructive line-clamp-2">{{ a.buffer.error }}</span>
      </button>
    </nav>
  </aside>
</template>
