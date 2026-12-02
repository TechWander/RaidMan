<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useRouter } from 'vue-router'
import { api } from '@/api'
import type { CommandOutput, DiskInfo, RaidArray } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import EmptyState from '@/components/EmptyState.vue'
import Modal from '@/components/Modal.vue'
import DiskPicker from '@/components/DiskPicker.vue'
import { arrayTone, assertCommandSuccess, commandOutputText, errorMessage, splitDevices } from '@/utils/format'

const router = useRouter()
const arrays = ref<RaidArray[]>([])
const disks = ref<DiskInfo[]>([])
const loading = ref(true)
const busy = ref(false)
const error = ref('')
const success = ref('')
const modal = ref<'create' | 'assemble' | 'build' | 'output' | null>(null)
const output = ref('')

const createForm = reactive({
  array: '/dev/md0', level: 'raid1', devices: '', metadata: '1.2', name: '',
  chunk: '', layout: '', bitmap: '', assume_clean: false, run: true, force: false,
})
const assembleForm = reactive({ array: '/dev/md0', devices: '', uuid: '', scan: false, run: true, force: false, readonly: false })
const buildForm = reactive({ array: '/dev/md0', level: 'raid1', devices: '', chunk: '', run: true, force: false })

async function refresh(): Promise<void> {
  loading.value = true
  try {
    const [arrayData, diskData] = await Promise.all([api.arrays(), api.disks()])
    arrays.value = arrayData
    disks.value = diskData
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    loading.value = false
  }
}

// 阵列成员只记设备名，按名字排除已被占用的盘（新版后端也会直接标记 member_of），
// 剩下的才是可点选候选；已挂载的盘由 DiskPicker 置为不可选。
const freeDisks = computed(() => {
  const used = new Set(
    arrays.value.flatMap((array) =>
      array.members.map((member) => member.device.split('/').pop() ?? member.device),
    ),
  )
  return disks.value.filter((disk) => !disk.member_of && !used.has(disk.name))
})

async function run(action: () => Promise<CommandOutput>): Promise<void> {
  busy.value = true
  error.value = ''
  success.value = ''
  try {
    const result = await action()
    assertCommandSuccess(result)
    output.value = commandOutputText(result)
    modal.value = 'output'
    success.value = '操作已完成。'
    await refresh()
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function create(): Promise<void> {
  const devices = splitDevices(createForm.devices)
  if (!createForm.array || !devices.length) {
    error.value = '请填写阵列设备与至少一个成员设备。'
    return
  }
  if (!window.confirm(`将在 ${createForm.array} 创建 ${createForm.level.toUpperCase()}，并写入以下设备：${devices.join(', ')}。是否继续？`)) return
  await run(() => api.createArray({
    array: createForm.array,
    level: createForm.level,
    devices,
    metadata: createForm.metadata,
    name: createForm.name || undefined,
    chunk_size: createForm.chunk || undefined,
    layout: createForm.layout || undefined,
    bitmap: createForm.bitmap || undefined,
    assume_clean: createForm.assume_clean,
    run: createForm.run,
    force: createForm.force,
  }))
}

async function assemble(): Promise<void> {
  await run(() => api.assemble({
    array: assembleForm.scan ? undefined : assembleForm.array || undefined,
    devices: splitDevices(assembleForm.devices),
    uuid: assembleForm.uuid || undefined,
    scan: assembleForm.scan,
    run: assembleForm.run,
    force: assembleForm.force,
    readonly: assembleForm.readonly,
  }))
}

async function build(): Promise<void> {
  const devices = splitDevices(buildForm.devices)
  if (!buildForm.array || !devices.length) {
    error.value = '请填写阵列设备与成员设备。'
    return
  }
  await run(() => api.build({
    array: buildForm.array, level: buildForm.level, devices, chunk_size: buildForm.chunk || undefined,
    run: buildForm.run, force: buildForm.force,
  }))
}

async function examine(array: RaidArray): Promise<void> {
  await run(() => api.examine(array.name, array.members[0]?.device))
}

async function stop(array: RaidArray): Promise<void> {
  if (!window.confirm(`停止 ${array.path}？停止前必须确保阵列未挂载且数据已备份。`)) return
  await run(() => api.stop(array.name))
}

onMounted(refresh)
</script>

<template>
  <PageHeader title="阵列管理" subtitle="创建、装配、检查、停止阵列，并进入成员级管理。">
    <template #actions>
      <button class="btn" @click="modal = 'assemble'">装配阵列</button>
      <button class="btn" @click="modal = 'build'">Build</button>
      <button class="btn primary" @click="modal = 'create'">＋ 创建阵列</button>
    </template>
  </PageHeader>

  <div v-if="error" class="alert error">{{ error }}</div>
  <div v-if="success" class="alert success">{{ success }}</div>
  <section class="card">
    <header class="card-header"><div><h2>全部阵列</h2><p>状态来自 Linux sysfs，与 CLI 实时一致</p></div><button class="btn small" @click="refresh">刷新</button></header>
    <div v-if="loading" class="loading skeleton">正在扫描阵列…</div>
    <EmptyState v-else-if="!arrays.length" title="没有活动阵列" message="创建新阵列，或从已有成员装配阵列。" />
    <div v-else class="table-wrap">
      <table>
        <thead><tr><th>名称 / 路径</th><th>UUID</th><th>级别</th><th>成员</th><th>元数据</th><th>状态</th><th class="align-end">操作</th></tr></thead>
        <tbody>
          <tr v-for="array in arrays" :key="array.uuid">
            <td><RouterLink :to="`/arrays/${encodeURIComponent(array.name)}`" class="cell-title">{{ array.name }}</RouterLink><span class="cell-sub">{{ array.path }}</span></td>
            <td class="mono cell-uuid" :title="array.uuid">{{ array.uuid }}</td>
            <td>{{ array.level.toUpperCase() }}</td>
            <td>{{ array.members.length }} 块</td>
            <td>{{ array.metadata }}</td>
            <td><StatusBadge :tone="arrayTone(array.state, array.degraded)">{{ array.degraded ? `降级 ${array.degraded}` : array.state }}</StatusBadge></td>
            <td class="align-end"><div class="row-actions"><button class="btn small ghost" @click="examine(array)">Examine</button><button class="btn small danger" @click="stop(array)">停止</button></div></td>
          </tr>
        </tbody>
      </table>
    </div>
  </section>

  <Modal v-if="modal === 'create'" title="创建 RAID 阵列" wide @close="modal = null">
    <div class="notice warning">此操作会写入成员设备的 md 元数据。请确认设备未挂载、无重要数据，并已准备备份。</div>
    <div class="form-grid" style="margin-top:18px">
      <div class="field"><label>阵列设备</label><input v-model="createForm.array" placeholder="/dev/md0" /></div>
      <div class="field"><label>RAID 级别</label><select v-model="createForm.level"><option value="raid0">RAID0</option><option value="raid1">RAID1</option><option value="raid5">RAID5</option><option value="raid6">RAID6</option><option value="raid10">RAID10</option><option value="linear">linear</option></select></div>
      <div class="field full"><label>本机可用磁盘（点击选为成员）</label><DiskPicker v-model="createForm.devices" :disks="freeDisks" /></div>
      <div class="field full"><label>成员设备（整盘或分区，每行一个）</label><textarea v-model="createForm.devices" placeholder="/dev/sda&#10;/dev/sdb" /></div>
      <div class="field"><label>阵列名称</label><input v-model="createForm.name" placeholder="可选，默认 local" /></div>
      <div class="field"><label>元数据版本</label><select v-model="createForm.metadata"><option>1.2</option><option>1.1</option><option>1.0</option><option>default</option></select></div>
      <div class="field"><label>Chunk 大小</label><input v-model="createForm.chunk" placeholder="如 512K" /></div>
      <div class="field"><label>Layout</label><input v-model="createForm.layout" placeholder="如 left-symmetric" /></div>
      <div class="field"><label>Bitmap</label><input v-model="createForm.bitmap" placeholder="可选：internal / none" /></div>
      <div class="field full"><label>执行选项</label><div class="checkbox-row">
        <label class="checkbox-field"><input v-model="createForm.force" type="checkbox" /> --force</label>
        <label class="checkbox-field"><input v-model="createForm.run" type="checkbox" /> 创建后立即运行</label>
        <label class="checkbox-field"><input v-model="createForm.assume_clean" type="checkbox" /> --assume-clean</label>
      </div></div>
    </div>
    <div class="form-actions"><button class="btn" @click="modal = null">取消</button><button class="btn primary" :disabled="busy" @click="create">确认创建</button></div>
  </Modal>

  <Modal v-if="modal === 'assemble'" title="装配已有阵列" @close="modal = null">
    <div class="form-grid">
      <div class="field full"><label>阵列设备</label><input v-model="assembleForm.array" :disabled="assembleForm.scan" placeholder="/dev/md0" /></div>
      <div class="field full"><label>本机可用磁盘（点击选为成员）</label><DiskPicker v-model="assembleForm.devices" :disks="freeDisks" /></div>
      <div class="field full"><label>成员设备</label><textarea v-model="assembleForm.devices" placeholder="/dev/sda&#10;/dev/sdb" /></div>
      <div class="field"><label>按 UUID 装配</label><input v-model="assembleForm.uuid" placeholder="可选" /></div>
      <div class="field full"><label>执行选项</label><div class="checkbox-row">
        <label class="checkbox-field"><input v-model="assembleForm.scan" type="checkbox" /> --scan</label>
        <label class="checkbox-field"><input v-model="assembleForm.run" type="checkbox" /> --run</label>
        <label class="checkbox-field"><input v-model="assembleForm.readonly" type="checkbox" /> 只读装配</label>
        <label class="checkbox-field"><input v-model="assembleForm.force" type="checkbox" /> --force</label>
      </div></div>
    </div>
    <div class="form-actions"><button class="btn" @click="modal = null">取消</button><button class="btn primary" :disabled="busy" @click="assemble">开始装配</button></div>
  </Modal>

  <Modal v-if="modal === 'build'" title="Build 无元数据阵列" @close="modal = null">
    <div class="notice warning">Build 模式不写 md 元数据，重启后不会自动装配，仅用于特殊兼容场景。</div>
    <div class="form-grid" style="margin-top:18px">
      <div class="field"><label>阵列设备</label><input v-model="buildForm.array" /></div>
      <div class="field"><label>级别</label><select v-model="buildForm.level"><option value="raid0">RAID0</option><option value="raid1">RAID1</option><option value="linear">linear</option></select></div>
      <div class="field full"><label>本机可用磁盘（点击选为成员）</label><DiskPicker v-model="buildForm.devices" :disks="freeDisks" /></div>
      <div class="field full"><label>成员设备</label><textarea v-model="buildForm.devices" /></div>
      <div class="field"><label>Chunk</label><input v-model="buildForm.chunk" /></div>
      <div class="field full"><label>执行选项</label><div class="checkbox-row">
        <label class="checkbox-field"><input v-model="buildForm.run" type="checkbox" /> --run</label>
        <label class="checkbox-field"><input v-model="buildForm.force" type="checkbox" /> --force</label>
      </div></div>
    </div>
    <div class="form-actions"><button class="btn" @click="modal = null">取消</button><button class="btn primary" :disabled="busy" @click="build">Build</button></div>
  </Modal>

  <Modal v-if="modal === 'output'" title="命令执行结果" wide @close="modal = null"><pre class="terminal">{{ output }}</pre></Modal>
</template>
