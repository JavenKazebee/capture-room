<script setup lang="ts">
import { computed, ref } from 'vue'
import { Plus, X } from '@lucide/vue'
import { useLayoutStore } from '@/stores/layout'
import { Input } from '@/components/ui/input'

/** A source's tags as a draft, saved with the rest of the form. Suggests tags already in use. */
const tags = defineModel<string[]>({ required: true })

const layout = useLayoutStore()
const draft = ref('')

const has = (t: string) => tags.value.some((x) => x.toLowerCase() === t.toLowerCase())

const suggestions = computed(() => {
  const q = draft.value.trim().toLowerCase()
  return layout.allTags.filter((t) => !has(t) && (!q || t.toLowerCase().includes(q))).slice(0, 8)
})

function add(tag: string) {
  const t = tag.trim()
  if (t && !has(t)) tags.value = [...tags.value, t]
  draft.value = ''
}

function remove(tag: string) {
  tags.value = tags.value.filter((t) => t !== tag)
}

// Enter adds the tag rather than saving the sheet; with nothing typed it saves as usual.
function onEnter(e: KeyboardEvent) {
  if (!draft.value.trim()) return
  e.preventDefault()
  add(draft.value)
}
</script>

<template>
  <div class="flex flex-col gap-2">
    <div v-if="tags.length" class="flex flex-wrap gap-1">
      <span v-for="t in tags" :key="t" class="inline-flex items-center gap-0.5 rounded-full bg-secondary pl-2 pr-0.5 h-6 text-xs">
        {{ t }}
        <button
          type="button"
          class="size-5 grid place-items-center rounded-full text-muted-foreground hover:text-foreground hover:bg-accent"
          :aria-label="`Remove ${t}`"
          @click="remove(t)"
        >
          <X class="size-3" />
        </button>
      </span>
    </div>
    <Input v-model="draft" placeholder="Add a tag" maxlength="40" aria-label="New tag" @keydown.enter="onEnter" />
    <div v-if="suggestions.length" class="flex flex-wrap gap-1">
      <button
        v-for="t in suggestions"
        :key="t"
        type="button"
        class="inline-flex items-center gap-1 rounded-full border border-dashed h-6 px-2 text-xs text-muted-foreground hover:text-foreground hover:border-foreground/40"
        @click="add(t)"
      >
        <Plus class="size-3" /> {{ t }}
      </button>
    </div>
  </div>
</template>
