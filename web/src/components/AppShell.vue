<script setup lang="ts">
import { onMounted, onUnmounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useAuthStore } from '@/stores/auth'
import { api } from '@/api'
import type { Capabilities } from '@/api/types'

const route = useRoute()
const router = useRouter()
const auth = useAuthStore()
const capabilities = ref<Capabilities | null>(null)
const mobileOpen = ref(false)

const navigation = [
  { path: '/', label: '运行总览', icon: 'grid' },
  { path: '/arrays', label: '阵列管理', icon: 'layers' },
  { path: '/disks', label: '磁盘与分区', icon: 'disk' },
  { path: '/diagnostics', label: '故障诊断', icon: 'pulse' },
  { path: '/recovery', label: '数据恢复', icon: 'shield' },
  { path: '/migration', label: '阵列迁移', icon: 'arrows' },
  { path: '/settings', label: '兼容命令与审计', icon: 'terminal' },
]

function isActive(path: string): boolean {
  if (path === '/') return route.path === '/'
  return route.path.startsWith(path)
}

async function signOut(): Promise<void> {
  await auth.logout()
  await router.push({ name: 'login' })
}

function handleUnauthorized(): void {
  auth.expire()
  void router.push({ name: 'login' })
}

onMounted(async () => {
  window.addEventListener('raidman:unauthorized', handleUnauthorized)
  try {
    capabilities.value = await api.capabilities()
    if (!auth.user) await auth.fetchMe()
  } catch {
    // 总览页会显示后端不可达，侧栏仍可操作。
  }
})

onUnmounted(() => window.removeEventListener('raidman:unauthorized', handleUnauthorized))
</script>

<template>
  <div class="shell">
    <aside class="sidebar" :class="{ open: mobileOpen }">
      <RouterLink class="brand" to="/">
        <span class="brand-mark">R</span>
        <span><strong>RAIDman</strong><small>存储控制台</small></span>
      </RouterLink>
      <nav class="nav-list">
        <RouterLink
          v-for="item in navigation"
          :key="item.path"
          :to="item.path"
          class="nav-item"
          :class="{ active: isActive(item.path) }"
          @click="mobileOpen = false"
        >
          <span class="nav-icon" aria-hidden="true">{{ item.icon === 'grid' ? '▦' : item.icon === 'layers' ? '▤' : item.icon === 'disk' ? '◫' : item.icon === 'pulse' ? '⌁' : item.icon === 'shield' ? '◇' : item.icon === 'arrows' ? '⇄' : '›_' }}</span>
          {{ item.label }}
        </RouterLink>
      </nav>
      <div class="sidebar-footer">
        <div class="backend-state">
          <span class="dot" :class="capabilities?.backend === 'simulation' ? 'warning' : 'success'"></span>
          {{ capabilities?.backend === 'simulation' ? '模拟后端' : 'Linux 系统后端' }}
        </div>
        <div class="user-row">
          <span class="avatar">{{ auth.user?.username.slice(0, 1).toUpperCase() || 'A' }}</span>
          <span class="user-name">{{ auth.user?.username || 'admin' }}</span>
          <button class="icon-button" title="退出登录" aria-label="退出登录" @click="signOut">⎋</button>
        </div>
      </div>
    </aside>
    <div v-if="mobileOpen" class="sidebar-backdrop" @click="mobileOpen = false"></div>
    <div class="main-column">
      <header class="topbar">
        <div class="topbar-inner">
          <button class="mobile-menu icon-button" @click="mobileOpen = !mobileOpen">☰</button>
          <div class="breadcrumb">RAIDman <span>/</span> {{ route.meta.title || '控制台' }}</div>
          <div class="topbar-right">
            <span class="security-label">JWT 已认证</span>
            <span class="avatar small">{{ auth.user?.username.slice(0, 1).toUpperCase() || 'A' }}</span>
            <span class="topbar-user">{{ auth.user?.username || 'admin' }}</span>
            <!-- 侧栏在窄屏被收起，退出必须留在顶栏，否则手机上找不到登出入口。 -->
            <button class="btn small" @click="signOut">退出登录</button>
          </div>
        </div>
      </header>
      <main class="content"><RouterView /></main>
    </div>
  </div>
</template>
