<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { useRouter } from 'vue-router'
import { api } from '@/api'
import type { Diagnostic, DiskInfo, RaidArray } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import EmptyState from '@/components/EmptyState.vue'
import { arrayTone, errorMessage, formatBytes } from '@/utils/format'

const router = useRouter()
const arrays = ref<RaidArray[]>([])
const disks = ref<DiskInfo[]>([])
const diagnostics = ref<Diagnostic[]>([])
const loading = ref(true)
const error = ref('')

const degraded = computed(() => arrays.value.filter((array) => array.degraded > 0 || array.state.toLowerCase().includes('degraded')))
const healthy = computed(() => arrays.value.length - degraded.value.length)
const capacity = computed(() => disks.value.reduce((sum, disk) => sum + disk.size_bytes, 0))
const critical = computed(() => diagnostics.value.filter((item) => item.severity === 'critical'))
// loop 盘是测试用的虚拟设备，不计入物理磁盘数量，避免总览夸大真实硬件规模。
const loopDisks = computed(() => disks.value.filter((disk) => disk.transport === 'loop'))
const physicalDisks = computed(() => disks.value.length - loopDisks.value.length)

async function refresh(): Promise<void> {
  loading.value = true
  error.value = ''
  await loadOverview()
  loading.value = false
}

// 静默刷新：热插物理盘或阵列同步进度变化时自动更新，不清空已有画面。
async function refreshQuietly(): Promise<void> {
  if (loading.value || document.hidden) return
  if (await loadOverview()) error.value = ''
}

async function loadOverview(): Promise<boolean> {
  try {
    const [arrayData, diskData, diagnosticData] = await Promise.all([api.arrays(), api.disks(), api.diagnostics()])
    arrays.value = arrayData
    disks.value = diskData
    diagnostics.value = diagnosticData
    return true
  } catch (cause) {
    error.value = errorMessage(cause)
    return false
  }
}

let timer: number | undefined

onMounted(async () => {
  await refresh()
  timer = window.setInterval(refreshQuietly, 10000)
})

onUnmounted(() => {
  if (timer) window.clearInterval(timer)
})
</script>

<template>
  <PageHeader title="运行总览" subtitle="实时掌握阵列冗余、成员健康与存储资源状态。">
    <template #actions>
      <button class="btn" @click="refresh">刷新状态</button>
      <button class="btn primary" @click="router.push('/arrays')">创建阵列</button>
    </template>
  </PageHeader>

  <div v-if="error" class="alert error">{{ error }}</div>
  <div v-if="loading" class="loading skeleton">正在扫描 Linux 块设备…</div>
  <template v-else>
    <section class="metrics">
      <article class="card metric"><div class="metric-label">活动阵列</div><div class="metric-value">{{ arrays.length }}</div><div class="metric-note">通过 sysfs 实时发现</div></article>
      <article class="card metric"><div class="metric-label">健康阵列</div><div class="metric-value">{{ healthy }}</div><div class="metric-note success">冗余状态正常</div></article>
      <article class="card metric"><div class="metric-label">降级阵列</div><div class="metric-value">{{ degraded.length }}</div><div class="metric-note" :class="degraded.length ? 'danger' : 'success'">{{ degraded.length ? '需要立即处理' : '未发现降级' }}</div></article>
      <article class="card metric"><div class="metric-label">物理磁盘</div><div class="metric-value">{{ physicalDisks }}</div><div class="metric-note">总容量 {{ formatBytes(capacity) }}{{ loopDisks.length ? ` · 另有 ${loopDisks.length} 个 loop 测试盘` : '' }}</div></article>
    </section>

    <div class="dashboard-grid">
      <section class="card">
        <header class="card-header"><div><h2>阵列状态</h2><p>点击阵列查看成员与管理操作</p></div><button class="btn small ghost" @click="router.push('/arrays')">全部阵列 →</button></header>
        <EmptyState v-if="!arrays.length" title="尚未创建阵列" message="使用 mdadm 兼容 CLI 或 Web 管理端创建第一个阵列。"><button class="btn primary" @click="router.push('/arrays')">创建阵列</button></EmptyState>
        <div v-else class="table-wrap">
          <table>
            <thead><tr><th>阵列</th><th>级别</th><th>成员</th><th>同步</th><th>状态</th></tr></thead>
            <tbody>
              <tr v-for="array in arrays" :key="array.uuid" @click="router.push(`/arrays/${encodeURIComponent(array.name)}`)" style="cursor:pointer">
                <td><span class="cell-title">{{ array.name }}</span><span class="cell-sub">{{ array.path }}</span></td>
                <td>{{ array.level.toUpperCase() }}</td>
                <td>{{ array.members.length }} 块</td>
                <td>
                  <div class="progress-cell">
                    <div class="progress"><span :style="{ width: `${array.sync_completed ?? 100}%` }"></span></div>
                    <span class="progress-text">{{ array.sync_completed ?? 100 }}%</span>
                  </div>
                </td>
                <td><StatusBadge :tone="arrayTone(array.state, array.degraded)">{{ array.degraded ? `降级 ${array.degraded}` : array.state }}</StatusBadge></td>
              </tr>
            </tbody>
          </table>
        </div>
      </section>

      <div class="stack">
        <section class="card">
          <header class="card-header"><div><h2>健康摘要</h2><p>基于成员状态与同步进度</p></div></header>
          <div class="card-body health-list">
            <div v-if="critical.length" v-for="item in critical.slice(0, 3)" :key="item.code + item.array" class="health-item">
              <span class="health-symbol danger">!</span><div><strong>{{ item.array }} · {{ item.code }}</strong><p>{{ item.message }}</p></div>
            </div>
            <div v-else class="health-item"><span class="health-symbol success">✓</span><div><strong>未发现严重异常</strong><p>所有阵列均可正常访问，建议保持定期一致性检查。</p></div></div>
            <div class="health-item"><span class="health-symbol warning">◷</span><div><strong>同步与重塑</strong><p>{{ arrays.filter((item) => (item.sync_completed ?? 100) < 100).length }} 个阵列正在同步或重塑。</p></div></div>
            <div class="health-item"><span class="health-symbol success">◇</span><div><strong>稳定身份映射</strong><p>盘位基于 UUID、序列号或 WWN，不依赖设备路径。</p></div></div>
          </div>
        </section>
        <section class="card"><div class="card-body"><div class="notice info"><strong>安全提示</strong><br />执行创建、分区或迁移前，请确认目标设备未被挂载，并已验证可用备份。</div></div></section>
      </div>
    </div>
  </template>
</template>
