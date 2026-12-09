<script setup>
/**
 * Git 配置 · 全局与项目级提交身份
 *
 * 全局身份写入 ~/.gitconfig；项目身份只写入所选仓库的 .git/config。
 * 所有读写都走系统原生 git config，不直接编辑配置文件，
 * 避免破坏 include、条件包含等用户自定义结构。
 */
import { onMounted, reactive, ref } from 'vue'
import PageHead from '../design/vue/ui/PageHead.vue'
import FieldInput from '../design/vue/ui/FieldInput.vue'
import AlertBox from '../design/vue/ui/AlertBox.vue'
import Icon from '../design/vue/ui/Icon.vue'
import { open } from '@tauri-apps/plugin-dialog'
import * as api from '../lib/api'
import { useToast } from '../lib/toast'
import { useEnvStore } from '../lib/store'

const toast = useToast()
const env = useEnvStore()

const gitConfig = ref(null)
const gitLoading = ref(false)
const gitError = ref('')
const gitSaving = ref(false)
const gitGlobalDraft = reactive({ name: '', email: '' })

const gitProjectPath = ref('')
const gitProject = ref(null)
const gitProjectDraft = reactive({ name: '', email: '' })
const gitProjectBusy = ref(false)

/** 读取全局 Git 身份（~/.gitconfig）与 Git 环境信息 */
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

/** 保存全局身份：git config --global user.name / user.email */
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

/** 选择项目目录并读取其 Git 身份 */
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
    await loadGitProject(picked)
  } catch (e) {
    toast(`选择目录失败：${e.message || e}`, 'danger')
  }
}

async function loadGitProject(path) {
  gitProjectBusy.value = true
  try {
    const info = await api.gitReadProject(path)
    gitProjectPath.value = path
    gitProject.value = info
    gitProjectDraft.name = info.localName || ''
    gitProjectDraft.email = info.localEmail || ''
  } catch (e) {
    gitProject.value = null
    gitProjectPath.value = ''
    toast(`读取项目失败：${e.message || e}`, 'danger')
  } finally {
    gitProjectBusy.value = false
  }
}

/** 保存项目级身份：git config --local user.name / user.email */
async function saveGitProject() {
  gitProjectBusy.value = true
  try {
    const info = await api.gitWriteProjectUser(
      gitProjectPath.value,
      gitProjectDraft.name.trim(),
      gitProjectDraft.email.trim(),
    )
    gitProject.value = info
    gitProjectDraft.name = info.localName || ''
    gitProjectDraft.email = info.localEmail || ''
    toast('已保存项目级 Git 身份')
  } catch (e) {
    toast(`保存失败：${e.message || e}`, 'danger')
  } finally {
    gitProjectBusy.value = false
  }
}

/** 清除项目级身份，回退到全局 */
async function clearGitProject() {
  gitProjectBusy.value = true
  try {
    const info = await api.gitClearProjectUser(gitProjectPath.value)
    gitProject.value = info
    gitProjectDraft.name = ''
    gitProjectDraft.email = ''
    toast('已清除项目级身份，将继承全局设置')
  } catch (e) {
    toast(`清除失败：${e.message || e}`, 'danger')
  } finally {
    gitProjectBusy.value = false
  }
}

onMounted(loadGitIdentity)
</script>

<template>
  <div class="kh-page">
    <PageHead
      title="Git 配置"
      desc="管理提交时使用的 Git 身份。全局身份写入 ~/.gitconfig，项目身份只影响所选仓库。"
    />

    <div class="kh-settings kh-collapse">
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

        <section class="anx-panel">
          <div class="anx-panel__head">
            <div><h2>项目身份</h2><p>git config --local</p></div>
          </div>
          <div class="anx-panel__body kh-settings-body">
            <p class="kh-set-desc">
              只对所选仓库生效，写入该仓库的 <code class="kh-code-inline">.git/config</code>，不影响其它项目。
            </p>
            <div class="kh-actions kh-wrap">
              <button class="anx-btn anx-btn--sm" :disabled="gitProjectBusy" @click="pickGitProject">
                <span v-if="gitProjectBusy" class="anx-btn__spinner" />
                <Icon v-else name="folder" :size="15" />
                {{ gitProjectPath ? '重新选择目录' : '选择项目目录' }}
              </button>
              <span v-if="gitProjectPath" class="kh-fine kh-mono" style="word-break: break-all">
                {{ gitProjectPath }}
              </span>
            </div>

            <template v-if="gitProject">
              <p v-if="!gitProject.isRepo" class="kh-fine">
                该目录不是 Git 仓库（未找到 .git），请选择项目根目录或仓库内的任意子目录。
              </p>
              <template v-else>
                <p class="kh-fine">
                  仓库根：<span class="kh-mono">{{ gitProject.root }}</span>
                </p>
                <FieldInput
                  v-model="gitProjectDraft.name"
                  label="项目用户名（user.name）"
                  :placeholder="
                    gitProject.effectiveName ? `继承全局：${gitProject.effectiveName}` : '未设置'
                  "
                  :hint="
                    gitProject.localName
                      ? '当前已设置项目级值'
                      : gitProject.effectiveName
                        ? '当前继承全局身份；填写并保存后会覆盖本项目'
                        : '项目和全局都未设置，提交前 git 会报错'
                  "
                  :spellcheck="false"
                  :disabled="gitProjectBusy"
                />
                <FieldInput
                  v-model="gitProjectDraft.email"
                  label="项目邮箱（user.email）"
                  type="email"
                  :placeholder="
                    gitProject.effectiveEmail ? `继承全局：${gitProject.effectiveEmail}` : '未设置'
                  "
                  :hint="
                    gitProject.localEmail
                      ? '当前已设置项目级值'
                      : gitProject.effectiveEmail
                        ? '当前继承全局身份；填写并保存后会覆盖本项目'
                        : '项目和全局都未设置，提交前 git 会报错'
                  "
                  :spellcheck="false"
                  :disabled="gitProjectBusy"
                />
                <div class="kh-actions kh-wrap">
                  <button
                    class="anx-btn anx-btn--primary anx-btn--sm"
                    :disabled="gitProjectBusy"
                    @click="saveGitProject"
                  >
                    <span v-if="gitProjectBusy" class="anx-btn__spinner" />
                    保存项目身份
                  </button>
                  <button
                    v-if="gitProject.localName || gitProject.localEmail"
                    class="anx-btn anx-btn--ghost anx-btn--sm"
                    :disabled="gitProjectBusy"
                    @click="clearGitProject"
                  >
                    清除项目级设置
                  </button>
                </div>
              </template>
            </template>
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
  </div>
</template>
