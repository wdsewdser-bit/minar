import './styles/app.css'
import { render } from 'solid-js/web'
import { MinarApp } from './MinarApp.tsx'

const root = document.getElementById('root')
if (root) {
  render(() => <MinarApp />, root)
}
