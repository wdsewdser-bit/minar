import test from "node:test";
import assert from "node:assert/strict";
import {explainError} from "../src/providerCore.ts";
test("AGY timeout has a specific actionable error, not a generic provider hint",()=>{assert.match(explainError("transport error: AGY_TIMEOUT: no output"),/AGY 响应超时.*失败.*重试/);assert.equal(explainError("AGY 回合已提交；等待输出"),"AGY 回合已提交；等待输出");});
