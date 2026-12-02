import { createRouter, createWebHistory } from 'vue-router'
import { getToken } from '@/api'

const router = createRouter({
  history: createWebHistory(),
  routes: [
    {
      path: '/login',
      name: 'login',
      component: () => import('@/views/LoginView.vue'),
      meta: { public: true, title: '登录' },
    },
    {
      path: '/',
      component: () => import('@/components/AppShell.vue'),
      children: [
        { path: '', name: 'dashboard', component: () => import('@/views/DashboardView.vue'), meta: { title: '总览' } },
        { path: 'arrays', name: 'arrays', component: () => import('@/views/ArraysView.vue'), meta: { title: '阵列管理' } },
        { path: 'arrays/:name', name: 'array-detail', component: () => import('@/views/ArrayDetailView.vue'), meta: { title: '阵列详情' } },
        { path: 'disks', name: 'disks', component: () => import('@/views/DisksView.vue'), meta: { title: '磁盘与分区' } },
        { path: 'diagnostics', name: 'diagnostics', component: () => import('@/views/DiagnosticsView.vue'), meta: { title: '故障诊断' } },
        { path: 'recovery', name: 'recovery', component: () => import('@/views/RecoveryView.vue'), meta: { title: '数据恢复' } },
        { path: 'migration', name: 'migration', component: () => import('@/views/MigrationView.vue'), meta: { title: '阵列迁移' } },
        { path: 'settings', name: 'settings', component: () => import('@/views/SettingsView.vue'), meta: { title: '兼容命令与审计' } },
      ],
    },
    { path: '/:pathMatch(.*)*', redirect: '/' },
  ],
})

router.beforeEach((to) => {
  const authenticated = Boolean(getToken())
  if (!to.meta.public && !authenticated) return { name: 'login', query: { redirect: to.fullPath } }
  if (to.meta.public && authenticated) return { name: 'dashboard' }
  document.title = `${String(to.meta.title || 'RAIDman')} · RAIDman`
  return true
})

router.afterEach(() => window.scrollTo(0, 0))

export default router
