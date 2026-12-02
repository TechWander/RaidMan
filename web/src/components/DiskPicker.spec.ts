import { mount } from '@vue/test-utils'
import { describe, expect, it } from 'vitest'
import DiskPicker from './DiskPicker.vue'
import type { DiskInfo } from '@/api/types'

function disk(name: string, transport: string, rotational: boolean | null = null, mounted = false): DiskInfo {
  return {
    name,
    path: `/dev/${name}`,
    size_bytes: 2 * 1024 ** 3,
    transport,
    rotational,
    mounted,
    partitions: [],
    healthy: true,
  }
}

describe('磁盘快选组件', () => {
  it('物理盘排在 loop 之前，点击后回写设备路径', async () => {
    const wrapper = mount(DiskPicker, {
      props: { disks: [disk('loop3', 'loop', true), disk('sdb', 'ata', false)], modelValue: '' },
    })

    const chips = wrapper.findAll('.disk-chip')
    expect(chips.map((chip) => chip.get('strong').text())).toEqual(['sdb', 'loop3'])
    expect(chips[1].classes()).toContain('virtual')
    expect(chips[0].text()).toContain('SSD')

    await chips[0].trigger('click')
    expect(wrapper.emitted('update:modelValue')?.[0]).toEqual(['/dev/sdb'])
  })

  it('已挂载的盘排到末尾且置为不可选', async () => {
    const wrapper = mount(DiskPicker, {
      props: { disks: [disk('vda', 'virtio', true, true), disk('sdb', 'ata', false)], modelValue: '' },
    })

    const chips = wrapper.findAll('.disk-chip')
    expect(chips.map((chip) => chip.get('strong').text())).toEqual(['sdb', 'vda'])
    expect(chips[1].attributes('disabled')).toBeDefined()
    expect(chips[1].text()).toContain('已挂载')

    await chips[1].trigger('click')
    expect(wrapper.emitted('update:modelValue')).toBeUndefined()
  })

  it('再次点击已选盘会把它移出成员，并保留其他选择', async () => {
    const wrapper = mount(DiskPicker, {
      props: { disks: [disk('sda', 'ata'), disk('sdb', 'ata')], modelValue: '/dev/sda\n/dev/sdb' },
    })

    expect(wrapper.findAll('.disk-chip.on')).toHaveLength(2)
    await wrapper.findAll('.disk-chip')[0].trigger('click')
    expect(wrapper.emitted('update:modelValue')?.[0]).toEqual(['/dev/sdb'])
  })
})
