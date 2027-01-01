import { serverText } from '../protocol/i18n/serverText.ts'
import { language } from '../theme/i18n.ts'

/** Translate a known server notice (never a normal user message). Accept both
 * backend phrasings of the quota account-ready template. */
export function timelineNoticeText(text: string, locale: string = language): string {
  const quota=/^\[Harness\] Quota notice: the (weekly|five-hour) quota is (\d+(?:\.\d+)?)% used and resets in about (\d+) minutes\. /.exec(text)
  if(quota&&locale==='zh'){
    const period=quota[1]==='weekly'?'周额度':'5 小时额度'
    const instruction=quota[1]==='weekly'?'请更新交接文档，记录已验证的结果、未完成事项和下一步。':'完成当前步骤、保存进度并记录交接，等待额度重置后自动唤醒。'
    return `额度收尾：${period}已用 ${quota[2]}%，约 ${quota[3]} 分钟后重置。${instruction}`
  }
  const match = /^Subscription: (5-hour|weekly) quota (\d+(?:\.\d+)?)% used; another account (?:is )?ready, the work goes on\.$/.exec(text)
  if (match) {
    if (locale !== 'zh') return text
    return `订阅额度提醒：${match[1] === '5-hour' ? '5 小时' : '每周'}额度已用 ${match[2]}%，有备用账号，任务不暂停。`
  }
  return serverText(text)
}
