import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { reportReactError, startErrorReporting } from '../lib/errors'
import PhoneApp from './PhoneApp'
import '../styles.css'

// Uncaught render errors go to GlitchTip too (when reporting is on).
createRoot(document.getElementById('root')!, { onUncaughtError: reportReactError }).render(
  <StrictMode>
    <PhoneApp />
  </StrictMode>,
)

void startErrorReporting('phone')
