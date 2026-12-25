export const revert = {
  "Conversation only": "仅上下文",
  "The conversation goes back to before this message, files stay as they are. You can undo it until you send the next message.":
    "撤回这条消息之后的对话上下文，不修改文件。发送下一条消息前可撤销。",
  "Files only": "仅文件",
  "The files go back to the checkpoint before this turn, the conversation stays as it is.":
    "把文件恢复到这一轮之前的检查点，对话上下文不变。",
  "Conversation and files": "上下文和文件",
  "Both the conversation and the files go back.": "同时回退对话上下文和文件。",
  "Go back to before turn {turn}": "回退到第 {turn} 轮之前",
  "This message and the turns after it are undone.": "目标：撤销这条消息及之后的回合。",
  "A turn is running. Stop it before you go back.": "回合运行中，请先停止再回退。",
  "This server cannot go back.": "当前服务不支持回退。",
  "This device may not restore files (right “exec”), so only the conversation can go back. To restore files, sign in as administrator on the computer itself.":
    "当前配对设备没有文件恢复（exec）权限，只能回退上下文。文件恢复需在电脑本机用管理员登录。",
  "Preparing the preview…": "预览中…",
  "Preview again": "重新预览",
  "Preview the changes": "预览影响",
  "Going back…": "回退中…",
  "Go back now": "确认回退",
  "What goes back": "回退方式",
  "Needs the right to restore files": "需要文件恢复权限",
  "Preview of going back": "回退预览",
  "Goes back to event {seq}": "回退范围 · 序号 {seq}",
  "The session has changed. Preview again.": "会话已变化，请重新预览。",
  "Messages that leave the context: {removed}, that come back: {restored}. The history stays complete.":
    "上下文移出 {removed} 条、恢复 {restored} 条消息。历史记录不会被删除。",
  "Files to change: {files}, conflicts: {conflicts}.": "计划变更 {files} 个文件，冲突 {conflicts} 个。",
  Remove: "移除",
  Restore: "恢复",
  "There are conflicts. Solve them and preview again, or let only the conversation go back.":
    "存在冲突。请先解决冲突并重新预览，或改为仅回退上下文。",
  "The list is too long to show all of it. Choose a later message to go back to.":
    "清单过长，未完整显示。请选择更近的回退目标。",
  "The preview changes no file and no message, and it stops no background job. The server checks everything again when you go back.":
    "预览不会修改文件或对话，也不会停止后台作业。确认后服务端会再次核对。",
  "The preview is not complete. Preview again.": "回退预览不完整，请重新预览。",
  "What goes back has changed. Preview again.": "回退范围已变化，请重新预览。",
  "Undone: the conversation is as it was before going back": "已撤销回退，对话恢复到回退前",
  "Going back stopped at an error while files were restored ({error}). Files restored: {restored}, not handled: {left}{context}.":
    "回退没有完成：恢复文件时出错后停止（{error}）。已恢复 {restored} 个文件，{left} 个未处理{context}。",
  "; the conversation did not go back": "；对话上下文未回退",
  "unknown path": "未知路径",
  " and others": " 等",
  "Went back only in part. Files that were changed elsewhere since then and are not overwritten: {changed} ({names}); files restored: {restored}{left}{context}.":
    "回退只完成了一部分：{changed} 个文件在那之后被别处改过，没有覆盖（{names}）；已恢复 {restored} 个文件{left}{context}。",
  ", not handled: {left}": "，另有 {left} 个未处理",
  "; the conversation went back": "；对话上下文已回退",
  "Went back only in part. Files restored: {restored}, not handled: {left}{context}.":
    "回退只完成了一部分：已恢复 {restored} 个文件，{left} 个未处理{context}。",
  "Going back was refused: {reason}": "回退被拒绝：{reason}",
  "the server gave no reason": "服务端没有说明原因",
  "Went back: {what}{files}": "回退已完成：{what}{files}",
  ", files restored: {restored}": "，已恢复 {restored} 个文件",
};
