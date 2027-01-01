import './styles/app.css'
import { render } from 'solid-js/web'
import { MinarApp } from './MinarApp.tsx'
import { language } from './theme/i18n.ts'

document.documentElement.lang = language === 'zh' ? 'zh-CN' : 'en'

const root = document.getElementById('root')
if (root) {
  render(() => <MinarApp />, root)
}
