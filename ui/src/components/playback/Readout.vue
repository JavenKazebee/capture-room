<script setup lang="ts">
/** A labelled time beside a transport, like Elapsed or Behind live. */
defineProps<{ label: string }>()
</script>

<template>
  <span class="flex flex-col items-end leading-tight num">
    <span class="text-[10px] uppercase tracking-wide text-muted-foreground font-sans">{{ label }}</span>
    <span class="text-lg"><slot /></span>
  </span>
</template>
