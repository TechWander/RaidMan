<script setup lang="ts">
defineProps<{ title?: string; message?: string }>()
</script>

<template>
  <div class="empty-state">
    <span class="empty-icon">◇</span>
    <h3>{{ title || '暂无数据' }}</h3>
    <p>{{ message || '当前后端没有返回可展示的资源。' }}</p>
    <slot />
  </div>
</template>
