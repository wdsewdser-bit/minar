import test from "node:test";
import assert from "node:assert/strict";
import {chatGptAuthorizationUrl} from "../src/chatgptCore.ts";
import {quotaWindowLabel} from "../src/usageCore.ts";
import {worstQuotaPercent} from "../src/uiCore.ts";
import {thinkingChoices, normalizeTarget, type ProviderStatus} from "../src/providerCore.ts";
import type {QuotaWindow} from "../src/types.ts";
test("ChatGPT authorization opens only the audited HTTPS issuer, without credentials",()=>{
  assert.equal(chatGptAuthorizationUrl("https://auth.openai.com/codex/device"),"https://auth.openai.com/codex/device");
  for(const url of ["javascript:alert(1)","http://auth.openai.com","https://evil.test","https://user:secret@auth.openai.com",undefined]) assert.throws(()=>chatGptAuthorizationUrl(url));
});
test("quota labels use actual duration, including free 30-day and nonstandard windows",()=>{
  const window=(minutes:number):QuotaWindow=>({id:"dynamic",window_minutes:minutes,source:"chatgpt",observed_at_ms:1});
  assert.equal(quotaWindowLabel(window(300)),"5 小时");assert.equal(quotaWindowLabel(window(10080)),"7 天");assert.equal(quotaWindowLabel(window(43200)),"30 天");assert.equal(quotaWindowLabel(window(90)),"90 分钟");
  assert.equal(quotaWindowLabel({...window(0),id:"unknown"}),"unknown");
});
test("resident quota indicator considers every returned window and does not add them",()=>{
  assert.equal(worstQuotaPercent([{windows:[{used_percent:1},{used_percent:92}]},{windows:[{used_percent:30}]}]),92);
  assert.equal(worstQuotaPercent([{windows:[]},{windows:[{used_percent:NaN}]}]),null);
});
test("ChatGPT settings expose only model-advertised efforts and normalize unsupported off",()=>{
  const provider={kind:"chatgpt",thinking_capabilities:{synthetic:{effort_levels:["low","medium","high","max"]}}} as unknown as ProviderStatus;
  assert.deepEqual(thinkingChoices(provider,"synthetic"),["low","medium","high"]);
  assert.equal(normalizeTarget({provider_id:"chatgpt",model_id:"synthetic",default_thinking:"off"},provider).default_thinking,"low");
});
