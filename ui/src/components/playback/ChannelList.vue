<script setup lang="ts">
import { Plus } from '@lucide/vue'
import { useNodesStore } from '@/stores/nodes'
import { usePlayoutStore } from '@/stores/playout'
import { Button } from '@/components/ui/button'
import StatusDot from '@/components/common/StatusDot.vue'
import { TRANSPORT } from './transport'

/** The playout channels, with what each is doing; `+` adds one. Shared by Playback and Replay. */
const selected = defineModel<string>('selected', { required: true })
const emit = defineEmits<{ add: [] }>()

const nodes = useNodesStore()
const playout = usePlayoutStore()
</script>

<template>
  <nav class="w-52 shrink-0 border-r border-border flex flex-col min-h-0" aria-label="Channels">
    <div class="flex items-center gap-2 pl-3 pr-2 h-10 border-b border-border shrink-0">
      <span class="text-xs font-semibold">Channels</span>
      <span class="num text-xs text-muted-foreground">{{ playout.channels.length }}</span>
      <div class="flex-1" />
      <Button size="icon" variant="ghost" class="size-7" title="New channel" aria-label="New channel" @click="emit('add')">
        <Plus class="size-4" />
      </Button>
    </div>
    <div class="flex-1 min-h-0 overflow-y-auto">
      <button
        v-for="c in playout.channels"
        :key="c.key"
        class="w-full text-left px-3 py-2 border-b border-border/60 flex flex-col gap-0.5"
        :class="c.key === selected ? 'bg-accent' : 'hover:bg-accent/40'"
        :aria-current="c.key === selected || undefined"
        @click="selected = c.key"
      >
        <span class="flex items-center gap-1.5 text-sm font-medium min-w-0">
          <StatusDot :status="c.error ? 'error' : TRANSPORT[playout.status.get(c.key)?.state ?? 'idle'].dot" />
          <span class="truncate">{{ c.display_name }}</span>
        </span>
        <span class="text-[11px] text-muted-foreground truncate">
          {{ TRANSPORT[playout.status.get(c.key)?.state ?? 'idle'].label }}
          <template v-if="playout.status.get(c.key)?.clip"> · {{ playout.status.get(c.key)!.clip!.name }}</template>
        </span>
        <span v-if="nodes.nodes.length > 1" class="text-[10px] uppercase tracking-wide text-muted-foreground">
          {{ nodes.nameOf(c.node_id) }}
        </span>
      </button>
    </div>
  </nav>
</template>
