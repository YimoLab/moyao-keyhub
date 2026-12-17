<script setup>
/**
 * Git 配置 · 全局与项目级提交身份
 *
 * 全局身份写入 ~/.gitconfig；项目身份只写入对应仓库的 .git/config。
 * 所有读写都走系统原生 git config，不直接编辑配置文件，
 * 避免破坏 include、条件包含等用户自定义结构。
 *
 * 项目列表保存在本机 localStorage；每次进入页面重新读取各仓库状态。
 */
import { computed, onMounted, reactive, ref } from 'vue'
import PageHead from '../design/vue/ui/PageHead.vue'
import PageSkeleton from '../components/PageSkeleton.vue'
import FieldInput from '../design/vue/ui/FieldInput.vue'
import TabBar from '../design/vue/ui/TabBar.vue'
import AlertBox from '../design/vue/ui/AlertBox.vue'
import EmptyState from '../design/vue/ui/EmptyState.vue'
import Icon from '../design/vue/ui/Icon.vue'
import { open } from '@tauri-apps/plugin-dialog'
import * as api from '../lib/api'
import { useToast } from '../lib/toast'
import { useEnvStore } from '../lib/store'

const toast = useToast()
const env = useEnvStore()

const PROJECTS_KEY = 'keyhub.git.projects.v1'
const SELECTED_KEY = 'keyhub.git.selected.v1'

/* ── 全局身份 ──────────────────────────────────────────────── */
const gitConfig = ref(null)
const gitLoading = ref(false)
const gitError = ref('')
const gitSaving = ref(false)
const gitGlobalDraft = reactive({ name: '', email: '' })

/* ── 项目列表 ──────────────────────────────────────────────── */
/** 当前标签页：global 全局身份 / projects 项目身份 */
const tab = ref('global')
/** 每项：{ path, name, info, error, loading } */
const projects = ref([])
const selectedPath = ref('')
const projectDraft = reactive({ name: '', email: '' })
const projectBusy = ref(false)
/** 首次进入页面：全局身份与项目状态读取完成前显示骨架屏 */
const initialLoading = ref(true)

const selectedProject = computed(
  () => projects.value.find((p) => p.path === selectedPath.value) || null,
)
const selectedInfo = computed(() => selectedProject.value?.info || null)
const draftDirty = computed(() => {
  const info = selectedInfo.value
  if (!info) return false
  return (
    projectDraft.name.trim() !== (info.localName || '') ||
    projectDraft.email.trim() !== (info.localEmail || '')
  )
})

function baseName(path) {
  const text = String(path || "")
  let end = text.length
  while (end > 0 && (text[end - 1] === "/" || text.charCodeAt(end - 1) === 92)) end -= 1
  if (!end) return text
  let start = end
  while (start > 0 && text[start - 1] !== "/" && text.charCodeAt(start - 1) !== 92) start -= 1
  return text.slice(start, end)
}

function readProjectPaths() {
  try {
    const raw = localStorage.getItem(PROJECTS_KEY)
    const list = raw ? JSON.parse(raw) : []
    return Array.isArray(list) ? list.filter((p) => typeof p === 'string' && p) : []
  } catch {
    return []
  }
}

function saveProjectPaths() {
  try {
    localStorage.setItem(PROJECTS_KEY, JSON.stringify(projects.value.map((p) => p.path)))
  } catch {
    /* 本机存储不可用时不影响当前会话 */
  }
}

function readSelectedPath() {
  try {
    return localStorage.getItem(SELECTED_KEY) || ''
  } catch {
    return ''
  }
}

function saveSelectedPath(path) {
  try {
    if (path) localStorage.setItem(SELECTED_KEY, path)
    else localStorage.removeItem(SELECTED_KEY)
  } catch {
    /* 忽略 */
  }
}

/** 列表项的状态标签 */
function projectState(p) {
  if (p.loading) return { text: '读取中', tone: 'neutral' }
  if (p.error || !p.info) return { text: '无法读取', tone: 'danger' }
  if (!p.info.isRepo) return { text: '不是 Git 仓库', tone: 'warn' }
  if (p.info.localName || p.info.localEmail) return { text: '项目身份', tone: 'ok' }
  if (p.info.effectiveName || p.info.effectiveEmail) return { text: '继承全局', tone: 'neutral' }
  return { text: '未设置身份', tone: 'warn' }
}

function syncDraft() {
  const info = selectedInfo.value
  projectDraft.name = info?.localName || ''
  projectDraft.email = info?.localEmail || ''
}

function selectProject(item) {
  selectedPath.value = item.path
  saveSelectedPath(item.path)
  syncDraft()
}

/** 列表行点击：展开该项目的编辑区；再点一次收起 */
function toggleProject(item) {
  if (selectedPath.value === item.path) {
    selectedPath.value = ''
    saveSelectedPath('')
    syncDraft()
    return
  }
  selectProject(item)
}

/** 读取单个项目状态 */
async function refreshProject(item) {
  item.loading = true
  item.error = ''
  try {
    item.info = await api.gitReadProject(item.path)
    item.remote = item.info?.isRepo
      ? await api.gitCheckRemote(item.path).catch(() => null)
      : null
  } catch (e) {
    item.info = null
    item.remote = null
    item.error = e.message || String(e)
  } finally {
    item.loading = false
  }
  if (selectedPath.value === item.path) syncDraft()
}

/* ── remote 兼容性一键修复 ─────────────────────────────────── */
const remoteBusy = ref('')

async function fixRemote(item) {
  if (remoteBusy.value) return
  remoteBusy.value = item.path
  try {
    item.remote = await api.gitFixRemoteAlias(item.path)
    toast('已把仓库 origin 改为使用 SSH 别名')
  } catch (e) {
    toast(`修复失败：${e.message || e}`, 'danger')
  } finally {
    remoteBusy.value = ''
  }
}

async function copyRemoteUrl(url) {
  try {
    await navigator.clipboard.writeText(url)
    toast('已复制 origin 地址')
  } catch {
    toast('复制失败，请手动选中复制', 'danger')
  }
}

/** 从本机列表移除项目（不改动仓库配置） */
function removeProject(path, silent = false) {
  const idx = projects.value.findIndex((p) => p.path === path)
  if (idx < 0) return
  projects.value.splice(idx, 1)
  saveProjectPaths()
  if (selectedPath.value === path) {
    const next = projects.value[idx] || projects.value[idx - 1] || null
    selectedPath.value = next?.path || ''
    saveSelectedPath(selectedPath.value)
    syncDraft()
  }
  if (!silent) toast('已从列表移除；仓库中的 Git 配置未改动', 'info')
}

/** 添加项目目录 */
async function addProject(path) {
  const exist = projects.value.find((p) => p.path === path)
  if (exist) {
    selectProject(exist)
    toast('该目录已在列表中', 'info')
    return
  }
  projects.value.push({ path, name: baseName(path), info: null, remote: null, error: '', loading: true })
  // push 进去的是原始对象；必须从数组读回响应式代理，
  // 否则 refreshProject 里对 loading / info 的修改不会触发视图更新。
  const item = projects.value[projects.value.length - 1]
  selectedPath.value = path
  saveProjectPaths()
  saveSelectedPath(path)
  syncDraft()
  await refreshProject(item)
  // 选到了仓库子目录时，与同一仓库根的已有项目合并
  const root = item.info?.root
  if (root) {
    const dup = projects.value.find((p) => p.path !== item.path && p.info?.root === root)
    if (dup) {
      removeProject(item.path, true)
      selectProject(dup)
      toast('该仓库已在列表中', 'info')
    }
  }
}

async function pickGitProject() {
  if (!api.isBackendAvailable()) {
    toast('后端未连接，暂时无法选择目录', 'danger')
    return
  }
  try {
    const picked = await open({
      directory: true,
      multiple: false,
      title: '选择 Git 项目目录',
    })
    if (!picked || typeof picked !== 'string') return
    await addProject(picked)
  } catch (e) {
    toast(`选择目录失败：${e.message || e}`, 'danger')
  }
}

/* ── 全局身份读写 ──────────────────────────────────────────── */
async function loadGitIdentity() {
  gitLoading.value = true
  gitError.value = ''
  try {
    const cfg = await api.readGitConfig()
    gitConfig.value = cfg
    gitGlobalDraft.name = cfg.user?.name || ''
    gitGlobalDraft.email = cfg.user?.email || ''
  } catch (e) {
    gitError.value = e.message || String(e)
  } finally {
    gitLoading.value = false
  }
}

async function saveGitGlobal() {
  gitSaving.value = true
  try {
    const cfg = await api.writeGitUser(gitGlobalDraft.name.trim(), gitGlobalDraft.email.trim())
    gitConfig.value = cfg
    gitGlobalDraft.name = cfg.user?.name || ''
    gitGlobalDraft.email = cfg.user?.email || ''
    toast('已保存全局 Git 身份')
    env.refreshEnv().catch(() => {})
  } catch (e) {
    toast(`保存失败：${e.message || e}`, 'danger')
  } finally {
    gitSaving.value = false
  }
}

/* ── 项目身份读写 ──────────────────────────────────────────── */
async function saveProject() {
  const item = selectedProject.value
  if (!item?.info?.isRepo) return
  projectBusy.value = true
  try {
    item.info = await api.gitWriteProjectUser(
      item.path,
      projectDraft.name.trim(),
      projectDraft.email.trim(),
    )
    syncDraft()
    toast('已保存项目级 Git 身份')
  } catch (e) {
    toast(`保存失败：${e.message || e}`, 'danger')
  } finally {
    projectBusy.value = false
  }
}

async function clearProject() {
  const item = selectedProject.value
  if (!item?.info?.isRepo) return
  projectBusy.value = true
  try {
    item.info = await api.gitClearProjectUser(item.path)
    syncDraft()
    toast('已清除项目级身份，将继承全局设置')
  } catch (e) {
    toast(`清除失败：${e.message || e}`, 'danger')
  } finally {
    projectBusy.value = false
  }
}

/** 读取本机保存的项目列表，并并行获取各仓库状态 */
async function loadProjects() {
  const paths = readProjectPaths()
  if (!paths.length) return
  projects.value = paths.map((path) => ({
    path,
    name: baseName(path),
    info: null,
    remote: null,
    error: '',
    loading: true,
  }))
  const saved = readSelectedPath()
  const first = paths.includes(saved) ? saved : paths[0]
  selectedPath.value = first
  saveSelectedPath(first)
  await Promise.all(projects.value.map((p) => refreshProject(p)))
  syncDraft()
}

onMounted(async () => {
  await Promise.all([loadGitIdentity(), loadProjects()])
  initialLoading.value = false
})
</script>

<template>
  <div class="kh-page">
    <PageHead
      title="Git 配置"
      desc="管理提交时使用的 Git 身份。全局身份对所有仓库生效，项目身份按仓库单独设置。"
    />

    <PageSkeleton v-if="initialLoading" variant="git" />

    <template v-else>
      <TabBar :active="tab">
        <button
          class="anx-tab"
          role="tab"
          :aria-selected="tab === 'global'"
          @click="tab = 'global'"
        >
          全局身份
        </button>
        <button
          class="anx-tab"
          role="tab"
          :aria-selected="tab === 'projects'"
          @click="tab = 'projects'"
        >
          项目身份
          <span v-if="projects.length" class="anx-tab__count">{{ projects.length }}</span>
        </button>
      </TabBar>

      <!-- ══════ 全局身份 ══════ -->
      <div v-if="tab === 'global'" class="kh-settings kh-collapse">
        <div class="kh-settings__col">
          <AlertBox
            v-if="gitError"
            tone="danger"
            title="Git 身份读取失败"
            :lines="[gitError]"
          />
          <AlertBox
            v-else-if="gitConfig && !gitConfig.available"
            tone="warn"
            title="未检测到 Git"
            text="安装 Git 后才能设置提交身份；可先到环境自检查看安装指引。"
          />

          <section class="anx-panel">
            <div class="anx-panel__head">
              <div><h2>全局身份</h2><p>git config --global</p></div>
            </div>
            <div class="anx-panel__body kh-settings-body">
              <p class="kh-set-desc">
                写入 <code class="kh-code-inline">~/.gitconfig</code>，对所有未单独设置身份的项目生效。
              </p>
              <FieldInput
                v-model="gitGlobalDraft.name"
                label="用户名（user.name）"
                placeholder="例如 Zhang San"
                :spellcheck="false"
                :disabled="gitLoading || gitSaving"
              />
              <FieldInput
                v-model="gitGlobalDraft.email"
                label="邮箱（user.email）"
                type="email"
                placeholder="you@example.com"
                :spellcheck="false"
                :disabled="gitLoading || gitSaving"
              />
              <div class="kh-actions">
                <button
                  class="anx-btn anx-btn--primary anx-btn--sm"
                  :disabled="gitLoading || gitSaving"
                  @click="saveGitGlobal"
                >
                  <span v-if="gitSaving" class="anx-btn__spinner" />
                  {{ gitSaving ? '保存中…' : '保存全局身份' }}
                </button>
              </div>
            </div>
          </section>
        </div>

        <div class="kh-settings__col">
          <section class="anx-panel">
            <div class="anx-panel__head">
              <div><h2>Git 环境</h2><p>自动检测</p></div>
            </div>
            <div class="anx-panel__body kh-settings-body">
              <div class="kh-set-row">
                <div class="kh-set-main">
                  <div class="kh-set-title">版本</div>
                  <div class="kh-set-desc kh-mono">{{ gitConfig?.version || '未检测到 Git' }}</div>
                </div>
              </div>
              <div class="kh-set-row">
                <div class="kh-set-main">
                  <div class="kh-set-title">可执行文件</div>
                  <div class="kh-set-desc kh-mono" style="word-break: break-all">
                    {{ gitConfig?.path || '—' }}
                  </div>
                </div>
              </div>
              <div class="kh-set-row">
                <div class="kh-set-main">
                  <div class="kh-set-title">全局配置文件</div>
                  <div class="kh-set-desc kh-mono" style="word-break: break-all">
                    {{ gitConfig?.prettyGitconfigPath || '尚未创建' }}
                  </div>
                </div>
              </div>
              <div class="kh-set-row">
                <div class="kh-set-main">
                  <div class="kh-set-title">墨钥写入</div>
                  <div class="kh-set-desc">
                    {{ gitConfig?.managed ? '已写入域名密钥配置' : '无' }}
                  </div>
                </div>
              </div>
            </div>
          </section>

          <section class="anx-panel">
            <div class="anx-panel__head">
              <div><h2>身份优先级</h2></div>
            </div>
            <div class="anx-panel__body">
              <p class="kh-fine">
                项目级身份优先于全局身份。项目级没有设置时，提交会使用全局身份。
              </p>
              <p class="kh-fine">
                工作与个人账号混用时，为每个仓库单独设置项目身份即可，无需反复切换全局配置。
              </p>
            </div>
          </section>
        </div>
      </div>

      <!-- ══════ 项目身份 ══════ -->
      <section v-else class="anx-panel">
        <div class="anx-panel__head">
          <div><h2>项目身份</h2><p>git config --local · 按仓库单独设置</p></div>
          <div class="anx-panel__head-actions">
            <button
              class="anx-btn anx-btn--sm"
              :disabled="projectBusy"
              @click="pickGitProject"
            >
              <Icon name="plus" :size="15" />
              添加项目
            </button>
          </div>
        </div>
        <div class="anx-panel__body kh-settings-body">
          <p class="kh-set-desc">
            为单个仓库设置独立的提交身份，写入该仓库的
            <code class="kh-code-inline">.git/config</code>。项目列表保存在本机，下次打开仍会显示。
          </p>

          <ul v-if="projects.length" class="kh-git-list">
            <li
              v-for="p in projects"
              :key="p.path"
              class="kh-git-item"
              :class="{ 'is-open': p.path === selectedPath }"
            >
              <div class="kh-git-item__row">
                <button type="button" class="kh-git-item__pick" @click="toggleProject(p)">
                  <Icon name="branch" :size="15" class="kh-git-item__icon" />
                  <span class="kh-git-item__body">
                    <span class="kh-git-item__line">
                      <span class="kh-git-item__name" :title="p.path">{{ p.name }}</span>
                      <span class="anx-badge" :class="`anx-badge--${projectState(p).tone}`">
                        {{ projectState(p).text }}
                      </span>
                    </span>
                    <span class="kh-git-item__path kh-mono" :title="p.path">{{ p.path }}</span>
                  </span>
                </button>
                <div class="kh-git-item__actions">
                  <button
                    type="button"
                    class="anx-iconbtn"
                    title="重新读取"
                    :disabled="p.loading"
                    @click="refreshProject(p)"
                  >
                    <Icon name="refresh" :size="14" />
                  </button>
                  <button
                    type="button"
                    class="anx-iconbtn kh-git-item__remove"
                    title="从列表移除（不改动仓库配置）"
                    @click="removeProject(p.path)"
                  >
                    <Icon name="trash" :size="14" />
                  </button>
                </div>
              </div>

              <div v-if="p.path === selectedPath" class="kh-git-item__edit">
                <p v-if="p.loading" class="kh-fine">正在读取仓库信息…</p>
                <AlertBox
                  v-else-if="p.error"
                  tone="danger"
                  title="读取项目失败"
                  :lines="[p.error]"
                />
                <template v-else-if="p.info">
                  <AlertBox
                    v-if="!p.info.isRepo"
                    tone="warn"
                    title="不是 Git 仓库"
                    text="该目录及其上级目录中没有找到 .git，请添加项目根目录或仓库内的任意目录。"
                  />
                  <template v-else>
                    <p class="kh-fine kh-git-item__root">
                      仓库根：<span class="kh-mono">{{ p.info.root }}</span>
                    </p>

                    <!-- origin remote 与 SSH Config 的兼容性 -->
                    <template v-if="p.remote">
                      <AlertBox
                        v-if="!p.remote.ok"
                        tone="warn"
                        title="该仓库的 origin 不会命中现有 SSH Config"
                        :lines="[p.remote.message, p.remote.hint].filter(Boolean)"
                      />
                      <p v-else class="kh-fine">
                        <Icon name="check" :size="12" />
                        {{ p.remote.message }}
                      </p>
                      <div
                        v-if="p.remote.suggestedUrl"
                        class="kh-actions kh-wrap"
                      >
                        <button
                          class="anx-btn anx-btn--primary anx-btn--sm"
                          :disabled="remoteBusy === p.path"
                          @click="fixRemote(p)"
                        >
                          <span v-if="remoteBusy === p.path" class="anx-btn__spinner" />
                          把 origin 改为使用别名「{{ p.remote.fixAlias }}」
                        </button>
                        <button
                          class="anx-btn anx-btn--ghost anx-btn--sm"
                          type="button"
                          @click="copyRemoteUrl(p.remote.suggestedUrl)"
                        >
                          <Icon name="copy" :size="13" />
                          复制建议地址
                        </button>
                        <code class="kh-code-inline">{{ p.remote.suggestedUrl }}</code>
                      </div>
                    </template>

                    <div class="kh-git-item__fields">
                      <FieldInput
                        v-model="projectDraft.name"
                        label="项目用户名（user.name）"
                        :placeholder="
                          p.info.effectiveName ? `继承全局：${p.info.effectiveName}` : '未设置'
                        "
                        :hint="
                          p.info.localName
                            ? '当前已设置项目级值'
                            : p.info.effectiveName
                              ? '当前继承全局身份；填写并保存后会覆盖本项目'
                              : '项目和全局都未设置，提交前 git 会报错'
                        "
                        :spellcheck="false"
                        :disabled="projectBusy"
                      />
                      <FieldInput
                        v-model="projectDraft.email"
                        label="项目邮箱（user.email）"
                        type="email"
                        :placeholder="
                          p.info.effectiveEmail ? `继承全局：${p.info.effectiveEmail}` : '未设置'
                        "
                        :hint="
                          p.info.localEmail
                            ? '当前已设置项目级值'
                            : p.info.effectiveEmail
                              ? '当前继承全局身份；填写并保存后会覆盖本项目'
                              : '项目和全局都未设置，提交前 git 会报错'
                        "
                        :spellcheck="false"
                        :disabled="projectBusy"
                      />
                    </div>
                    <div class="kh-actions kh-wrap">
                      <button
                        class="anx-btn anx-btn--primary anx-btn--sm"
                        :disabled="projectBusy"
                        @click="saveProject"
                      >
                        <span v-if="projectBusy" class="anx-btn__spinner" />
                        保存项目身份
                      </button>
                      <button
                        v-if="p.info.localName || p.info.localEmail"
                        class="anx-btn anx-btn--ghost anx-btn--sm"
                        :disabled="projectBusy"
                        @click="clearProject"
                      >
                        清除项目级设置
                      </button>
                      <span v-if="draftDirty && !projectBusy" class="kh-fine">有未保存的修改</span>
                    </div>
                  </template>
                </template>
              </div>
            </li>
          </ul>

          <EmptyState
            v-else
            icon="branch"
            title="还没有添加项目"
            text="添加任意 Git 仓库，就能单独设置它的提交身份。"
          />
        </div>
      </section>
    </template>
  </div>
</template>
