import { mount } from '@vue/test-utils'
import { describe, expect, it } from 'vitest'
import PageHeader from './PageHeader.vue'

describe('页面标题组件', () => {
  it('渲染命名 actions 插槽中的操作按钮', () => {
    const wrapper = mount(PageHeader, {
      props: { title: '阵列管理', subtitle: '管理 RAID 阵列' },
      slots: { actions: '<button class="test-action">创建阵列</button>' },
    })

    expect(wrapper.get('h1').text()).toBe('阵列管理')
    expect(wrapper.get('.page-actions .test-action').text()).toBe('创建阵列')
  })
})
