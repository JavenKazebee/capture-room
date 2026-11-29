<script setup lang="ts">
import { toast } from 'vue-sonner'
import { useSourcesStore } from '@/stores/sources'
import { PROFILE_OPTIONS } from '@/lib/decklink'
import { useSubmit } from '@/composables/useSubmit'
import type { DecklinkCardDto } from '@/types/generated/DecklinkCardDto'
import type { DecklinkProfile } from '@/types/generated/DecklinkProfile'
import FormField from '@/components/FormField.vue'
import OptionSelect from '@/components/OptionSelect.vue'

/** How a Decklink card's connectors split into sub-devices. A node setting, saved on change, not with the form. */
const props = defineProps<{ nodeId: string; card: DecklinkCardDto }>()
const emit = defineEmits<{ changed: [] }>()

const store = useSourcesStore()
const submit = useSubmit(
  async (profile: DecklinkProfile) => {
    await store.setDecklinkProfile(props.nodeId, props.card.key, profile)
    toast.success(`${props.card.name} profile changed`)
    emit('changed')
  },
  () => `Couldn't change ${props.card.name}'s profile`,
  { notify: true, nodeId: () => props.nodeId },
)
const { saving } = submit

function set(v: unknown) {
  const profile = v as DecklinkProfile
  if (profile !== props.card.profile) void submit.run(profile)
}
</script>

<template>
  <FormField :label="`${card.name} profile`">
    <OptionSelect :model-value="card.profile" :options="PROFILE_OPTIONS" :disabled="saving" @update:model-value="set" />
  </FormField>
  <p class="-mt-1.5 text-xs text-muted-foreground">
    Applies to the whole card and is saved right away. Sources and outputs on the card restart, and their recordings stop.
  </p>
</template>
