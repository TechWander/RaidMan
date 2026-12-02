<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { useRouter } from 'vue-router'
import { api } from '@/api'
import type { Diagnostic, Severity } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import EmptyState from '@/components/EmptyState.vue'
import { errorMessage } from '@/utils/format'

const router = useRouter()
const diagnostics = ref<Diagnostic[]>([])
const loading = ref(true)
const exporting = ref(false)
const error = ref('')
const filter = ref<'all' | Severity>('all')

const severityRank: Record<Severity, number> = { critical: 2, warning: 1, info: 0 }

// 同级别下把盘体硬件问题排前面：不先换盘，重建/恢复类建议只是循环失败。
function priority(item: Diagnostic): number {
  return item.code.startsWith('DISK_') ? 0 : 1
}

const ordered = computed(() => [...diagnostics.value].sort((left, right) => {
  const rank = severityRank[right.severity] - severityRank[left.severity]
  return rank || priority(left) - priority(right)
}))

const filtered = computed(() => ordered.value.filter((item) => filter.value === 'all' || item.severity === filter.value))
const criticalCount = computed(() => diagnostics.value.filter((item) => item.severity === 'critical').length)
const warningCount = computed(() => diagnostics.value.filter((item) => item.severity === 'warning').length)

async function refresh(): Promise<void> {
  loading.value = true
  try {
    diagnostics.value = await api.diagnostics()
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    loading.value = false
  }
}

onMounted(refresh)

// 导出整份巡检报告（阵列 + 盘健康）：运维需要归档或喂给外部监控，
// 接口靠 Bearer 鉴权，因此只能在前端转成 blob 触发下载。
async function exportReport(): Promise<void> {
  exporting.value = true
  error.value = ''
  try {
    const report = await api.inspectionReport()
    const stamp = report.generated_at.replace(/[-:]/g, '').replace('T', '-').slice(0, 15)
    const blob = new Blob([`${JSON.stringify(report, null, 2)}\n`], { type: 'application/json' })
    const url = URL.createObjectURL(blob)
    const link = document.createElement('a')
    link.href = url
    link.download = `raidman-report-${stamp}.json`
    link.click()
    URL.revokeObjectURL(url)
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    exporting.value = false
  }
}
</script>

<template>
  <PageHeader title="故障诊断" subtitle="识别降级、故障成员、同步异常，并给出可执行的处置建议。">
    <template #actions><button class="btn" @click="refresh">重新诊断</button><button class="btn" :disabled="exporting" @click="exportReport">{{ exporting ? '导出中…' : '导出巡检报告' }}</button><button class="btn primary" @click="router.push('/recovery')">制定恢复计划</button></template>
  </PageHeader>
  <div v-if="error" class="alert error">{{ error }}</div>
  <section class="metrics">
    <article class="card metric"><div class="metric-label">严重问题</div><div class="metric-value">{{ criticalCount }}</div><div class="metric-note danger">需要立即处理</div></article>
    <article class="card metric"><div class="metric-label">警告</div><div class="metric-value">{{ warningCount }}</div><div class="metric-note">同步或容量风险</div></article>
    <article class="card metric"><div class="metric-label">诊断条目</div><div class="metric-value">{{ diagnostics.length }}</div><div class="metric-note">阵列状态 · 盘体健康</div></article>
    <article class="card metric"><div class="metric-label">检查范围</div><div class="metric-value" style="font-size:21px">MD / SMART</div><div class="metric-note">成员 · 冗余 · 同步 · 盘体健康</div></article>
  </section>
  <section class="card"><header class="card-header"><div><h2>诊断结果</h2><p>故障证据与推荐处置步骤</p></div><select v-model="filter" style="padding:7px 10px;border:1px solid var(--border);border-radius:7px"><option value="all">全部级别</option><option value="critical">严重</option><option value="warning">警告</option><option value="info">正常</option></select></header>
    <div v-if="loading" class="loading skeleton">正在分析阵列…</div>
    <EmptyState v-else-if="!filtered.length" title="没有匹配的诊断" message="当前筛选条件下没有诊断条目。" />
    <div v-else class="card-body diagnostic-list">
      <article v-for="(item, index) in filtered" :key="`${item.array}-${item.code}-${index}`" class="card diagnostic">
        <span class="health-symbol" :class="item.severity">{{ item.severity === 'critical' ? '!' : item.severity === 'warning' ? '!' : '✓' }}</span>
        <div><h3>{{ item.message }}</h3><p><span class="code">{{ item.array }} · {{ item.code }}</span></p><ul><li v-for="evidence in item.evidence" :key="evidence">证据：{{ evidence }}</li></ul><ul><li v-for="recommendation in item.recommendations" :key="recommendation">建议：{{ recommendation }}</li></ul></div>
        <StatusBadge :tone="item.severity === 'critical' ? 'danger' : item.severity === 'warning' ? 'warning' : 'success'">{{ item.severity === 'critical' ? '严重' : item.severity === 'warning' ? '警告' : '正常' }}</StatusBadge>
      </article>
    </div>
  </section>
</template>
