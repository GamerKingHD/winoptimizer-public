<script setup lang="ts">
import { computed } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import AppSidebar from './components/AppSidebar.vue'

const route = useRoute()
const router = useRouter()
const resumedFromElevation = computed(() => route.query.resumed === 'elevation')

function dismissResumed() {
  const query = { ...route.query }
  delete query.resumed
  delete query.operation
  void router.replace({ query })
}
</script>

<template>
  <div class="app-shell">
    <AppSidebar />
    <main class="main-area">
      <div v-if="resumedFromElevation" class="resume-banner" role="status">
        <span>Finished after administrator approval. The result is recorded in History &amp; Undo.</span>
        <button type="button" @click="dismissResumed">Dismiss</button>
      </div>
      <div class="main-scroll">
        <router-view v-slot="{ Component }">
          <transition name="page" mode="out-in">
            <keep-alive>
              <component :is="Component" />
            </keep-alive>
          </transition>
        </router-view>
      </div>
    </main>
  </div>
</template>

<style scoped>
.app-shell {
  display: flex;
  height: 100vh;
  overflow: hidden;
  background: var(--bg-base);
}

.main-area {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  background: var(--bg-base);
}

.resume-banner {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-3) var(--space-8);
  border-bottom: 1px solid var(--border-default);
  background: var(--color-primary-100);
  color: var(--text-primary);
  font-size: var(--text-sm);
}

.resume-banner button {
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: transparent;
  color: inherit;
  cursor: pointer;
  padding: var(--space-1) var(--space-3);
}

.main-scroll {
  flex: 1;
  width: 100%;
  min-width: 0;
  box-sizing: border-box;
  overflow-y: auto;
  padding: var(--space-6) var(--space-8);
}

.page-enter-active {
  transition: opacity var(--duration-normal) var(--ease-out);
}
.page-enter-from { opacity: 0; }

@media (max-width: 700px) {
  .main-scroll {
    padding: var(--space-4);
  }

}
</style>
