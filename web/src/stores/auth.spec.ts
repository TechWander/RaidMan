import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createPinia, setActivePinia } from 'pinia'
import { api } from '@/api'
import { useAuthStore } from '@/stores/auth'

describe('认证状态', () => {
  beforeEach(() => {
    localStorage.clear()
    setActivePinia(createPinia())
    vi.restoreAllMocks()
  })

  it('登录后保存 JWT 与用户信息', async () => {
    vi.spyOn(api, 'login').mockResolvedValue({
      access_token: 'test-token',
      token_type: 'bearer',
      expires_in: 3600,
      user: { username: 'admin', role: 'administrator' },
    })
    const store = useAuthStore()
    await store.login('admin', 'password')
    expect(store.isAuthenticated).toBe(true)
    expect(store.user?.username).toBe('admin')
    expect(localStorage.getItem('raidman.access_token')).toBe('test-token')
  })

  it('后端不可达时退出仍清除本地凭据', async () => {
    localStorage.setItem('raidman.access_token', 'old-token')
    vi.spyOn(api, 'logout').mockRejectedValue(new Error('offline'))
    const store = useAuthStore()
    await store.logout()
    expect(store.isAuthenticated).toBe(false)
    expect(localStorage.getItem('raidman.access_token')).toBeNull()
  })

  it('令牌过期会清空用户状态', () => {
    localStorage.setItem('raidman.access_token', 'expired')
    const store = useAuthStore()
    store.user = { username: 'admin', role: 'administrator' }
    store.expire()
    expect(store.token).toBeNull()
    expect(store.user).toBeNull()
  })
})
