<script setup lang="ts">
import logoUrl from "../assets/remoteops-logo.png";

withDefaults(
  defineProps<{
    size?: number;
  }>(),
  {
    size: 36,
  },
);
</script>

<template>
  <img
    class="remoteops-mark"
    :src="logoUrl"
    :width="size"
    :height="size"
    alt=""
    aria-hidden="true"
    decoding="async"
  />
</template>
