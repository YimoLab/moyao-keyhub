/**
 * 主题适配层：把墨钥原有的 useTheme() 接口接到鉴枢设计系统的主题引擎上。
 *
 * 支持三种模式：light / dark / system（跟随系统）。
 * - 设计系统的 themeState 始终是解析后的 light | dark；
 * - 模式保存在 localStorage 的 keyhub.theme.mode，供首帧脚本提前解析；
 * - 后端偏好 prefs.theme 是最终权威，设置页与启动时会把模式同步回来。
 */
import { ref } from 'vue'
import {
  applyTheme,
  themeState,
  toggleTheme as anxToggleTheme,
} from '../design/vue/lib/theme'

const LEGACY_KEY = 'keyhub-theme'
const MODE_KEY = 'keyhub.theme.mode'

/** 当前模式：light | dark | system */
export const themeMode = ref('system')

function normalizeMode(mode) {
  return mode === 'light' || mode === 'dark' || mode === 'system' ? mode : 'system'
}

function systemPrefersDark() {
  try {
    return window.matchMedia('(prefers-color-scheme: dark)').matches
  } catch {
    return false
  }
}

function resolveTheme(mode) {
  return mode === 'system' ? (systemPrefersDark() ? 'dark' : 'light') : mode
}

function readMode() {
  try {
    const saved = localStorage.getItem(MODE_KEY)
    if (saved === 'light' || saved === 'dark' || saved === 'system') return saved
    // 兼容旧版：没有模式键时，把首帧已解析的主题视为用户显式选择
    const legacyMode = localStorage.getItem('authnexus.theme')
    if (legacyMode === 'light' || legacyMode === 'dark') return legacyMode
    return 'system'
  } catch {
    return 'system'
  }
}

function writeMode(mode) {
  try {
    localStorage.setItem(MODE_KEY, mode)
  } catch {
    /* 隐私模式等场景下写入失败不影响当前会话 */
  }
}

function applyMode(mode) {
  const next = normalizeMode(mode)
  themeMode.value = next
  writeMode(next)
  applyTheme(resolveTheme(next))
}

/* 系统主题变化：仅在「跟随系统」模式下实时应用 */
let mediaQuery = null
function watchSystemTheme() {
  if (mediaQuery || typeof window === 'undefined' || !window.matchMedia) return
  mediaQuery = window.matchMedia('(prefers-color-scheme: dark)')
  const onChange = () => {
    if (themeMode.value === 'system') applyTheme(resolveTheme('system'))
  }
  if (mediaQuery.addEventListener) mediaQuery.addEventListener('change', onChange)
  else mediaQuery.addListener(onChange)
}

export function useTheme() {
  const theme = themeState

  /** 启动时应用本机保存的模式；首帧脚本已经设置过一次，这里补齐响应式状态与监听 */
  function initTheme() {
    applyMode(readMode())
    watchSystemTheme()
  }

  /** 与后端偏好对齐（后端是权威；只在 prefs 可用时调用） */
  function syncThemeMode(mode) {
    applyMode(normalizeMode(mode))
  }

  /** 定向设置模式；设置页使用 */
  function setThemeMode(mode) {
    applyMode(mode)
  }

  /**
   * 顶栏切换按钮：在亮色/暗色之间切换，并把模式固定为切换后的值。
   * 保留设计系统的圆形涟漪过渡。
   */
  function toggleTheme(opts = {}) {
    const next = anxToggleTheme(opts)
    themeMode.value = next
    writeMode(next)
    return next
  }

  return { theme, themeMode, initTheme, syncThemeMode, setThemeMode, toggleTheme }
}
