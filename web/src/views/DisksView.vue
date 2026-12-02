<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { api } from '@/api'
import type { Capabilities, DiskHealth, DiskInfo, PartitionPlan, PartitionSpec, SlotMapping } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import EmptyState from '@/components/EmptyState.vue'
import Modal from '@/components/Modal.vue'
import { assertCommandSuccess, commandOutputText, errorMessage, formatBytes } from '@/utils/format'
import {
  diskHealthLabel,
  diskHealthTone,
  healthConclusion,
  healthMetrics,
  healthSummary,
  healthTone,
  kernelStateText,
  smartNote,
  smartSummary,
} from '@/utils/health'

const disks = ref<DiskInfo[]>([])
const slots = ref<SlotMapping[]>([])
const health = ref<DiskHealth[]>([])
const healthBusy = ref(false)
const healthError = ref('')
const lastHealthScan = ref('')
const capabilities = ref<Capabilities | null>(null)
const loading = ref(true)
const busy = ref(false)
const error = ref('')
const success = ref('')
const lastScan = ref('')
const hideLoop = ref(false)
const bindDisk = ref<DiskInfo | null>(null)
const bindSlot = ref('')
const resolveSelector = ref('')
const resolvedDisk = ref<DiskInfo | null>(null)
const specsText = ref(JSON.stringify([
  { disk: '/dev/sdb', label: 'data-a', size_mib: 1024, type_code: '0xFD00' },
  { disk: '/dev/sdc', label: 'data-b', size_mib: 1024, type_code: '0xFD00' },
], null, 2))
const partitionPlan = ref<PartitionPlan | null>(null)
const confirmDestructive = ref(false)
const wipeSignatures = ref(true)
const output = ref('')
const showOutput = ref(false)

const slotByIdentity = computed(() => new Map(slots.value.map((mapping) => [mapping.identity, mapping])))
const simulationMode = computed(() => capabilities.value?.backend === 'simulation')
const emptyDiskMessage = computed(() => simulationMode.value
  ? '模拟后端尚未载入磁盘状态。可通过 RAIDMAN_STATE_FILE 提供测试磁盘，或切换到系统后端枚举真实设备。'
  : '请检查后端权限与 /sys/class/block。')
const visibleDisks = computed(() => hideLoop.value ? disks.value.filter((disk) => disk.transport !== 'loop') : disks.value)
const loopCount = computed(() => disks.value.filter((disk) => disk.transport === 'loop').length)
const healthByName = computed(() => new Map(health.value.map((item) => [item.name, item])))
const physicalCount = computed(() => disks.value.filter((disk) => disk.transport !== 'loop').length)
const healthSummaryText = computed(() => healthSummary(health.value, physicalCount.value))
const healthIssueCount = computed(() => health.value.filter((item) => item.status !== 'info').length)

function healthOf(disk: DiskInfo): DiskHealth | undefined {
  return healthByName.value.get(disk.name)
}

// 与后端 DiskInfo::stable_key 同序：wwn → serial → uuid → by-path → dev_id，
// 少了 by-path 会让没有 by-id 链接的机器（virtio、精简 udev）算出不同身份、盘位对不上。
function stableKey(disk: DiskInfo): string {
  return disk.wwn || disk.serial || disk.uuid || disk.by_path || disk.dev_id || `unknown:${disk.name}`
}

function mediaLabel(disk: DiskInfo): string {
  if (disk.transport === 'loop') return 'loop 镜像'
  if (disk.rotational === true) return '机械盘 HDD'
  if (disk.rotational === false) return '固态盘 SSD'
  return '未知介质'
}

function diskCardTone(disk: DiskInfo): 'success' | 'warning' | 'danger' {
  if (!disk.healthy) return 'danger'
  return disk.member_of || disk.mounted ? 'warning' : 'success'
}

function diskCardState(disk: DiskInfo): string {
  if (!disk.healthy) return '异常'
  if (disk.member_of) return `成员 ${disk.member_of}`
  return disk.mounted ? '已挂载' : '空闲'
}

function parseSpecs(): PartitionSpec[] | null {
  try {
    const value = JSON.parse(specsText.value)
    if (!Array.isArray(value) || !value.length) throw new Error('规格必须是非空数组')
    return value as PartitionSpec[]
  } catch (cause) {
    error.value = `分区规格 JSON 无效：${errorMessage(cause)}`
    return null
  }
}

async function refresh(): Promise<void> {
  loading.value = true
  try {
    await loadDisks()
  } finally {
    loading.value = false
  }
}

async function loadDisks(): Promise<boolean> {
  try {
    const [diskData, slotData, capabilityData] = await Promise.all([api.disks(), api.slots(), api.capabilities()])
    disks.value = diskData
    slots.value = slotData
    capabilities.value = capabilityData
    lastScan.value = new Date().toLocaleTimeString('zh-CN', { hour12: false })
    return true
  } catch (cause) {
    error.value = errorMessage(cause)
    return false
  }
}

// 后端每次请求都重扫 /sys/block，新插入的物理盘会在下一轮轮询里自动出现。
async function autoScan(): Promise<void> {
  if (loading.value || busy.value || document.hidden) return
  if (await loadDisks()) error.value = ''
}

/// 硬盘健康巡检：后端有 120s TTL 缓存，refresh=true 才重跑 smartctl。
async function loadHealth(force = false): Promise<void> {
  if (healthBusy.value) return
  healthBusy.value = true
  healthError.value = ''
  try {
    health.value = await api.diskHealth(force)
    lastHealthScan.value = new Date().toLocaleTimeString('zh-CN', { hour12: false })
    if (!health.value.length && physicalCount.value) {
      healthError.value = '没有可采集的物理盘（loop 设备不纳入健康采集）。'
    }
  } catch (cause) {
    healthError.value = errorMessage(cause)
  } finally {
    healthBusy.value = false
  }
}

let timer: number | undefined

onMounted(async () => {
  await refresh()
  // 健康采集有秒级开销，放后台跑，不阻塞磁盘列表首次渲染。
  void loadHealth(false)
  timer = window.setInterval(autoScan, 15000)
})

onUnmounted(() => {
  if (timer) window.clearInterval(timer)
})

async function bind(): Promise<void> {
  if (!bindDisk.value || !bindSlot.value.trim()) return
  busy.value = true
  error.value = ''
  try {
    await api.bindSlot(bindDisk.value.path, bindSlot.value.trim())
    success.value = `已将 ${bindDisk.value.path} 绑定到盘位 ${bindSlot.value.trim()}。`
    bindDisk.value = null
    bindSlot.value = ''
    await refresh()
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function reconcile(): Promise<void> {
  busy.value = true
  try {
    slots.value = await api.reconcileSlots()
    success.value = '盘位注册表已按稳定身份更新。'
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function resolve(): Promise<void> {
  if (!resolveSelector.value.trim()) return
  if (simulationMode.value && !disks.value.length) {
    resolvedDisk.value = null
    error.value = '模拟后端没有磁盘数据，请先通过 RAIDMAN_STATE_FILE 载入测试磁盘。'
    return
  }
  try {
    resolvedDisk.value = await api.resolveSlot(resolveSelector.value.trim())
  } catch (cause) {
    resolvedDisk.value = null
    error.value = errorMessage(cause)
  }
}

async function planPartitions(): Promise<void> {
  const specs = parseSpecs()
  if (!specs) return
  busy.value = true
  error.value = ''
  partitionPlan.value = null
  try {
    partitionPlan.value = await api.partitionPlan(specs)
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function applyPartitions(): Promise<void> {
  const specs = parseSpecs()
  if (!specs || !confirmDestructive.value) return
  if (!window.confirm('即将重写磁盘分区表。此操作不可撤销，是否确认？')) return
  busy.value = true
  try {
    const results = await api.partitionApply(specs, true, wipeSignatures.value)
    results.forEach(assertCommandSuccess)
    output.value = results.map(commandOutputText).join('\n')
    showOutput.value = true
    success.value = '分区操作已完成，可选取新分区创建 RAID。'
    partitionPlan.value = null
    confirmDestructive.value = false
    await refresh()
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}
</script>

<template>
  <PageHeader title="磁盘与分区" subtitle="自动扫描 /sys/class/block 发现物理盘，基于 UUID、序列号、WWN 或控制器路径维持稳定盘位。">
    <template #actions>
      <span v-if="lastScan" class="scan-note">自动检测中 · 上次扫描 {{ lastScan }}</span>
      <button v-if="loopCount" class="btn" @click="hideLoop = !hideLoop">{{ hideLoop ? `显示 ${loopCount} 个 loop 盘` : `隐藏 ${loopCount} 个 loop 盘` }}</button>
      <button class="btn" @click="refresh">刷新设备</button>
      <button class="btn primary" :disabled="busy" @click="reconcile">同步盘位映射</button>
    </template>
  </PageHeader>

  <div v-if="error" class="alert error">{{ error }}</div>
  <div v-if="success" class="alert success">{{ success }}</div>
  <section class="card" style="margin-bottom:20px"><div class="card-body">
    <div class="resolve-row">
      <div class="field"><label>按槽位 / UUID / 序列号 / 路径解析当前设备</label><input v-model="resolveSelector" placeholder="如 A、wwn-… 或 /dev/sda" @keyup.enter="resolve" /></div>
      <button class="btn" @click="resolve">解析身份</button>
      <StatusBadge v-if="resolvedDisk" tone="success">{{ resolvedDisk.path }} · {{ resolvedDisk.name }}</StatusBadge>
    </div>
  </div></section>

  <section class="card" style="margin-bottom:20px">
    <header class="card-header">
      <div><h2>硬盘健康巡检</h2><p>{{ healthSummaryText }}{{ lastHealthScan ? ` · 采集于 ${lastHealthScan}` : '' }}</p></div>
      <button class="btn" :disabled="healthBusy" @click="loadHealth(true)">{{ healthBusy ? '采集中…' : health.length ? '重新采集' : '采集硬盘健康' }}</button>
    </header>
    <div v-if="healthError" class="notice warning" style="margin:0 22px 18px">{{ healthError }}</div>
    <div v-if="healthBusy && !health.length" class="loading skeleton">正在读取内核状态与 SMART…</div>
    <div v-else-if="!health.length" class="card-body"><p class="page-subtitle">采集范围：内核 device/state、md 坏块计数，以及系统 smartctl 提供的 SMART 指标（温度、通电时长、重映射/待映射扇区、闪存寿命）；loop 镜像盘不采集。</p></div>
    <div v-else class="table-wrap"><table class="health-table"><thead><tr><th>设备</th><th>SMART</th><th>指标</th><th class="align-end">结论</th></tr></thead><tbody>
      <tr v-for="item in health" :key="item.name">
        <td class="mono">{{ item.path }}<em v-if="item.member_of" class="member-tag">{{ item.member_of }}</em><span class="cell-sub plain">{{ item.transport || 'block' }} · {{ kernelStateText(item) }}</span></td>
        <td>{{ smartSummary(item) }}<em v-if="smartNote(item)" class="cell-sub">{{ smartNote(item) }}</em></td>
        <td>{{ healthMetrics(item) }}</td>
        <td class="align-end"><StatusBadge :tone="healthTone(item)">{{ item.issues.length ? `${item.issues.length} 项` : '正常' }}</StatusBadge><span class="cell-sub plain">{{ healthConclusion(item) }}</span></td>
      </tr>
    </tbody></table></div>
  </section>

  <div v-if="loading" class="loading skeleton">正在扫描块设备…</div>
  <EmptyState v-else-if="!disks.length" title="未发现物理磁盘" :message="emptyDiskMessage" />
  <EmptyState v-else-if="!visibleDisks.length" title="没有物理盘" message="当前只发现 loop 测试设备，取消隐藏后可查看。" />
  <section v-else class="disk-grid" style="margin-bottom:28px">
    <article v-for="disk in visibleDisks" :key="disk.name" class="card disk-card">
      <div class="disk-head"><div style="display:flex;gap:12px"><span class="disk-icon">◫</span><div><div class="disk-title">{{ disk.name }}</div><div class="disk-path">{{ disk.path }}</div></div></div><StatusBadge :tone="diskCardTone(disk)">{{ diskCardState(disk) }}</StatusBadge></div>
      <dl class="detail-list">
        <div><dt>容量</dt><dd>{{ formatBytes(disk.size_bytes) }}</dd></div>
        <div><dt>型号</dt><dd>{{ [disk.vendor, disk.model].filter(Boolean).join(' ') || '未知' }}</dd></div>
        <div><dt>介质</dt><dd>{{ mediaLabel(disk) }}{{ disk.removable ? ' · 可移动' : '' }}</dd></div>
        <div><dt>使用状态</dt><dd>{{ disk.member_of ? `阵列成员 ${disk.member_of}` : disk.mounted ? '已挂载' : '空闲' }}</dd></div>
        <div><dt>硬盘健康</dt><dd><StatusBadge :tone="diskHealthTone(disk, healthOf(disk))">{{ diskHealthLabel(disk, healthOf(disk)) }}</StatusBadge></dd></div>
        <div><dt>传输</dt><dd>{{ disk.transport || 'block' }}</dd></div>
        <div><dt>序列号</dt><dd>{{ disk.serial || '—' }}</dd></div>
        <div><dt>WWN</dt><dd>{{ disk.wwn || '—' }}</dd></div>
        <div v-if="!disk.wwn && !disk.serial && disk.by_path"><dt>控制器路径</dt><dd class="mono">{{ disk.by_path }}</dd></div>
        <div><dt>逻辑盘位</dt><dd>{{ slotByIdentity.get(stableKey(disk))?.slot || '未绑定' }}</dd></div>
      </dl>
      <div v-if="healthOf(disk)?.issues.length" class="notice warning">{{ healthOf(disk)!.issues.join(' ') }}</div>
      <div v-if="disk.partitions.length" class="partition-list"><div v-for="partition in disk.partitions" :key="partition.number" class="partition-row"><span class="mono">{{ partition.path }}<em v-if="partition.member_of" class="member-tag">{{ partition.member_of }}</em></span><span>{{ formatBytes(partition.size_bytes) }}</span></div></div>
      <div class="form-actions"><button class="btn small block" @click="bindDisk = disk; bindSlot = slotByIdentity.get(stableKey(disk))?.slot || ''">绑定盘位</button></div>
    </article>
  </section>

  <div class="two-column">
    <section class="card"><header class="card-header"><div><h2>盘位变化</h2><p>路径变化不会改变稳定身份</p></div></header><div class="table-wrap"><table><thead><tr><th>盘位</th><th>身份</th><th>路径变化</th></tr></thead><tbody>
      <tr v-for="mapping in slots" :key="mapping.identity"><td>{{ mapping.slot }}</td><td class="mono">{{ mapping.identity.slice(0, 18) }}…</td><td><StatusBadge :tone="mapping.status === 'missing' ? 'danger' : mapping.status === 'path_changed' || mapping.status === 'slot_changed' ? 'warning' : mapping.status === 'new' ? 'info' : 'success'">{{ mapping.status }}</StatusBadge><span class="cell-sub">{{ mapping.previous_path || '—' }} → {{ mapping.current_path || '缺失' }}</span></td></tr>
    </tbody></table></div></section>

    <section class="card"><header class="card-header"><div><h2>跨磁盘分区 RAID 规划器</h2><p>GPT · 1 MiB 对齐 · Linux RAID 分区类型</p></div></header><div class="card-body">
      <div class="notice warning">应用计划会重写指定磁盘的分区表。确认设备身份、卸载分区并准备备份后再继续。</div>
      <div class="field" style="margin-top:16px"><label>分区规格（JSON 数组）</label><textarea v-model="specsText" style="min-height:190px" /></div>
      <div class="form-actions"><button class="btn primary" :disabled="busy" @click="planPartitions">生成计划</button></div>
      <div v-if="partitionPlan" class="plan-view">
        <div v-for="partition in partitionPlan.partitions" :key="partition.device" class="command-line"><span>#{{ partition.number }}</span><code>{{ partition.device }} · {{ partition.label }} · {{ partition.size_mib }} MiB · start {{ partition.start_mib }}</code></div>
        <div v-for="(command, index) in partitionPlan.commands" :key="index" class="command-line"><span>$</span><code>{{ command.join(' ') }}</code></div>
      </div>
      <div v-if="partitionPlan" class="field" style="margin-top:16px"><label class="checkbox-field"><input v-model="confirmDestructive" type="checkbox" /> 我确认目标磁盘无重要数据，允许重写分区表</label><label class="checkbox-field"><input v-model="wipeSignatures" type="checkbox" /> 同时清除旧文件系统/RAID 签名</label></div>
      <div v-if="partitionPlan" class="form-actions"><button class="btn danger" :disabled="busy || !confirmDestructive" @click="applyPartitions">应用破坏性计划</button></div>
    </div></section>
  </div>

  <Modal v-if="bindDisk" title="绑定稳定盘位" @close="bindDisk = null">
    <p class="page-subtitle">{{ bindDisk.path }} · {{ bindDisk.serial || bindDisk.wwn || bindDisk.by_path || bindDisk.name }}</p>
    <div class="field" style="margin-top:18px"><label>逻辑盘位名称</label><input v-model="bindSlot" placeholder="如 A1 / front-left" /></div>
    <div class="form-actions"><button class="btn" @click="bindDisk = null">取消</button><button class="btn primary" :disabled="busy || !bindSlot.trim()" @click="bind">保存绑定</button></div>
  </Modal>
  <Modal v-if="showOutput" title="分区命令输出" wide @close="showOutput = false"><pre class="terminal">{{ output }}</pre></Modal>
</template>
