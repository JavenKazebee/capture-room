<script setup lang="ts">
import { Settings2 } from '@lucide/vue'
import { useNodesStore } from '@/stores/nodes'
import type { Source } from '@/stores/sources'
import { Button } from '@/components/ui/button'

/** The selected channel's side of Playback and Replay: its name and settings, then the page's monitor and transport. */
defineProps<{ channel: Source }>()
const emit = defineEmits<{ settings: [] }>()

const nodes = useNodesStore()
</script>

<template>
  <main class="flex-1 min-w-0 flex flex-col min-h-0">
    <div class="flex items-center gap-2 px-4 h-10 border-b border-border shrink-0">
      <span class="text-xs font-semibold truncate">{{ channel.display_name }}</span>
      <span v-if="nodes.nodes.length > 1" class="text-[10px] uppercase tracking-wide text-muted-foreground shrink-0">
        {{ nodes.nameOf(channel.node_id) }}
      </span>
      <div class="flex-1" />
      <Button size="sm" variant="outline" class="h-7 gap-1.5 text-xs" @click="emit('settings')">
        <Settings2 class="size-3.5" /> Channel settings
      </Button>
    </div>
    <div class="flex-1 min-h-0 overflow-y-auto p-4">
      <div class="max-w-4xl mx-auto flex flex-col gap-4">
        <slot />
      </div>
    </div>
  </main>
</template>
