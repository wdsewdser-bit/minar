// Alternate and stock UI use the same persisted preference; a save reloads the page.
import { language, locale } from '../protocol/i18n/translate.ts'

export { language, locale }
/** A pair of authored product strings, never a translation of user or model content. */
export const bi = (english: string, chinese: string): string =>
  language === 'zh' ? chinese : english
