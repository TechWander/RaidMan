<script setup lang="ts">
import { reactive, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useAuthStore } from '@/stores/auth'
import { errorMessage } from '@/utils/format'

const route = useRoute()
const router = useRouter()
const auth = useAuthStore()
const form = reactive({ username: 'admin', password: '' })
const error = ref('')
const submitting = ref(false)

async function submit(): Promise<void> {
  error.value = ''
  if (!form.username || !form.password) {
    error.value = '请输入用户名和密码。'
    return
  }
  submitting.value = true
  try {
    await auth.login(form.username, form.password)
    const redirect = typeof route.query.redirect === 'string' ? route.query.redirect : '/'
    await router.push(redirect)
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    submitting.value = false
  }
}
</script>

<template>
  <div class="login-page">
    <section class="login-story">
      <div class="login-brand"><span class="brand-mark">R</span> RAIDman</div>
      <div class="login-hero">
        <p class="eyebrow">NEXT-GENERATION STORAGE OPERATIONS</p>
        <h1>让每一块磁盘，<br />都处于掌控之中。</h1>
        <p>从阵列创建、健康诊断到在线迁移与故障恢复，在一个安全、可审计的控制台管理全部 RAID 生命周期。</p>
        <div class="login-features"><span>稳定盘位映射</span><span>分区成员</span><span>在线迁移</span></div>
      </div>
      <p class="login-copy">Linux MD 驱动 · mdadm 兼容 CLI · JWT 认证 REST API</p>
    </section>
    <section class="login-panel">
      <form class="login-form" @submit.prevent="submit">
        <h2>欢迎回来</h2>
        <p>登录 RAIDman 管理控制台</p>
        <div v-if="error" class="alert error" role="alert">{{ error }}</div>
        <div class="field">
          <label for="username">用户名</label>
          <input id="username" v-model="form.username" autocomplete="username" placeholder="admin" />
        </div>
        <div class="field">
          <label for="password">密码</label>
          <input id="password" v-model="form.password" type="password" autocomplete="current-password" placeholder="输入管理密码" />
        </div>
        <button class="btn primary block" type="submit" :disabled="submitting">
          {{ submitting ? '正在认证…' : '安全登录' }}
        </button>
        <div class="login-security"><span class="status-badge tone-success">JWT</span><span>所有 API 均需认证。凭据仅保存在当前浏览器，退出或令牌过期后立即失效。</span></div>
      </form>
    </section>
  </div>
</template>
