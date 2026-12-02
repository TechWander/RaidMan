import { defineStore } from 'pinia'
import { computed, ref } from 'vue'
import { api, getToken, setToken } from '@/api'
import type { UserInfo } from '@/api/types'

export const useAuthStore = defineStore('auth', () => {
  const token = ref<string | null>(getToken())
  const user = ref<UserInfo | null>(null)
  const loading = ref(false)

  const isAuthenticated = computed(() => Boolean(token.value))

  async function login(username: string, password: string): Promise<void> {
    loading.value = true
    try {
      const response = await api.login(username, password)
      token.value = response.access_token
      user.value = response.user
      setToken(token.value)
    } finally {
      loading.value = false
    }
  }

  async function fetchMe(): Promise<void> {
    if (!token.value) return
    user.value = await api.me()
  }

  async function logout(): Promise<void> {
    if (token.value) {
      try {
        await api.logout()
      } catch {
        // 服务端不可达时仍清除本地凭据，确保退出语义一致。
      }
    }
    token.value = null
    user.value = null
    setToken(null)
  }

  function expire(): void {
    token.value = null
    user.value = null
    setToken(null)
  }

  return { token, user, loading, isAuthenticated, login, fetchMe, logout, expire }
})
