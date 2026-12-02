import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api, setToken } from '@/api'

describe('API 客户端', () => {
  beforeEach(() => {
    localStorage.clear()
    vi.unstubAllGlobals()
  })

  it('请求自动携带 Bearer JWT', async () => {
    setToken('jwt-value')
    const fetchMock = vi.fn().mockResolvedValue(new Response('[]', {
      status: 200,
      headers: { 'content-type': 'application/json' },
    }))
    vi.stubGlobal('fetch', fetchMock)
    await expect(api.arrays()).resolves.toEqual([])
    const headers = fetchMock.mock.calls[0][1].headers as Headers
    expect(headers.get('authorization')).toBe('Bearer jwt-value')
  })

  it('401 会触发全局登录失效事件', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(
      JSON.stringify({ error: { code: 'UNAUTHORIZED', message: '登录过期' } }),
      { status: 401, headers: { 'content-type': 'application/json' } },
    )))
    const listener = vi.fn()
    window.addEventListener('raidman:unauthorized', listener)
    await expect(api.arrays()).rejects.toMatchObject({ status: 401, message: '登录过期' })
    expect(listener).toHaveBeenCalledOnce()
    window.removeEventListener('raidman:unauthorized', listener)
  })
})
