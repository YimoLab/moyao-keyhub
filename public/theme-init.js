/**
 * 首屏主题预置：在任何界面渲染前把 data-theme 设为目标值。
 * 独立成文件是为了兼容 Tauri 的 CSP（script-src 'self' 不允许内联脚本）。
 * 键名必须与 lib/theme.js 一致。
 */
;(function () {
  function resolve(mode) {
    if (mode === 'dark' || mode === 'light') return mode
    try {
      return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'
    } catch (e) {
      return 'light'
    }
  }
  try {
    var mode = localStorage.getItem('keyhub.theme.mode')
    var theme
    if (mode === 'light' || mode === 'dark' || mode === 'system') {
      theme = resolve(mode)
    } else {
      // 旧版本（样式重构前）使用 keyhub-theme，这里做一次无缝迁移
      theme = localStorage.getItem('authnexus.theme')
      if (theme !== 'dark' && theme !== 'light') {
        var legacy = localStorage.getItem('keyhub-theme')
        if (legacy === 'dark' || legacy === 'light') {
          theme = legacy
          localStorage.setItem('authnexus.theme', legacy)
        }
      }
      theme = resolve(theme)
    }
    document.documentElement.setAttribute('data-theme', theme)
  } catch (e) {
    document.documentElement.setAttribute('data-theme', 'light')
  }
})()
