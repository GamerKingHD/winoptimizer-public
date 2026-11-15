import { createApp } from 'vue'
import { createPinia } from 'pinia'
import router from './router'
import App from './App.vue'
import './assets/design-tokens.css'
import { executeResumedOperation, hasResumeOperationArgs, RESUME_RETURN_KEY } from './api/operation'
import { isTauri } from '@tauri-apps/api/core'

const app = createApp(App)
app.use(createPinia())
app.use(router)

router.isReady().then(async () => {
  if (!isTauri()) {
    app.mount('#app')
    return
  }
  if (await hasResumeOperationArgs()) {
    try {
      const record = await executeResumedOperation()
      if (record) {
        let returnRoute: string | null = null
        try {
          returnRoute = window.localStorage.getItem(RESUME_RETURN_KEY)
          window.localStorage.removeItem(RESUME_RETURN_KEY)
        } catch { returnRoute = null }
        if (returnRoute && returnRoute.startsWith('/') && returnRoute !== '/history') {
          await router.replace({ path: returnRoute, query: { resumed: 'elevation', operation: record.operation_id } })
        } else {
          await router.replace({ name: 'History', query: { operation: record.operation_id, resumed: 'elevation' } })
        }
      }
    } catch {
      await router.replace({ name: 'History', query: { resumed: 'elevation-failed' } })
    }
  }
  app.mount('#app')
})
