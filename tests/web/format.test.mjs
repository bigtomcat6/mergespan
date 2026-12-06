// SPDX-License-Identifier: AGPL-3.0-only
import { test } from "node:test";
import assert from "node:assert/strict";
import { setLocale } from "../../web/js/i18n.js";
import {
  checkStatus,
  clockTime,
  dateLabel,
  dateTime,
  duration,
  eventLabel,
  minutes,
  outcomeForReason,
  outcomeLabel,
  pauseLabel,
  phaseLabel,
  primeMinutes,
  reasonLabel,
  relativeTime,
  setTimezone,
  sourceLabel,
} from "../../web/js/format.js";

const now = new Date(2026, 11, 2, 12, 0, 0).getTime();

test.after(() => {
  setLocale("en");
  setTimezone("local");
});

test("shared enum labels stay stable in English and translate in Chinese", () => {
  setLocale("en");
  assert.equal(eventLabel("enqueued"), "Enqueued");
  assert.equal(eventLabel("merged"), "Merged");
  assert.equal(eventLabel("repository_renamed"), "Repository renamed");
  assert.equal(sourceLabel("panel"), "Dashboard");
  assert.equal(reasonLabel("check_failed"), "A required check failed");
  assert.equal(
    reasonLabel("workflow_permission"),
    "Workflow permission refusal",
  );
  assert.equal(pauseLabel("post_merge_mismatch"), "Post-merge verification found a mismatch");
  assert.equal(phaseLabel("validating"), "Validating");
  assert.equal(outcomeLabel("timeout"), "Timeout");
  assert.equal(outcomeLabel("workflow_permission"), "Workflow permission");
  assert.equal(outcomeForReason("workflow_permission"), "workflow_permission");
  assert.equal(outcomeForReason("merge_conflict"), "conflict");
  assert.equal(checkStatus({ status: "completed", conclusion: "success" }).label, "Passed");
  assert.equal(checkStatus({ status: "completed", conclusion: "failure" }).label, "Failed");
  assert.equal(checkStatus({ status: "completed", conclusion: "neutral" }).label, "Completed");
  assert.equal(checkStatus({ status: "in_progress" }, now).label, "Running");
  assert.equal(checkStatus({ status: "queued" }, now).label, "Queued");
  assert.equal(checkStatus(null, now).label, "Not started");

  setLocale("zh-CN");
  assert.equal(eventLabel("enqueued"), "已入队");
  assert.equal(eventLabel("merged"), "已合并");
  assert.equal(eventLabel("repository_renamed"), "仓库已重命名");
  assert.equal(sourceLabel("panel"), "仪表板");
  assert.equal(reasonLabel("check_failed"), "必需检查失败");
  assert.equal(reasonLabel("workflow_permission"), "工作流权限被拒绝");
  assert.equal(pauseLabel("post_merge_mismatch"), "合并后验证发现不一致");
  assert.equal(phaseLabel("validating"), "正在验证");
  assert.equal(outcomeLabel("timeout"), "超时");
  assert.equal(outcomeLabel("workflow_permission"), "工作流权限");
  assert.equal(checkStatus({ status: "completed", conclusion: "success" }).label, "通过");
  assert.equal(checkStatus({ status: "completed", conclusion: "failure" }).label, "失败");
  assert.equal(checkStatus({ status: "completed", conclusion: "neutral" }).label, "已完成");
  assert.equal(checkStatus({ status: "in_progress" }, now).label, "正在运行");
  assert.equal(checkStatus({ status: "queued" }, now).label, "已排队");
  assert.equal(checkStatus(null, now).label, "未开始");
});

test("relative and duration strings use locale-aware compact units", () => {
  setLocale("en");
  assert.equal(relativeTime(now - 5 * 60000, now), "5m ago");
  assert.equal(relativeTime(now + 2 * 3600000, now), "in 2h");
  assert.equal(relativeTime(now - 3 * 86400000, now), "3d ago");
  assert.equal(relativeTime(now - 10000, now), "just now");
  assert.equal(relativeTime(NaN, now), "unknown");
  assert.equal(duration(65000), "1m 5s");
  assert.equal(duration(3720000), "1h 2m");
  assert.equal(duration(45000), "45s");
  assert.equal(primeMinutes(3600000), "60′");
  assert.equal(minutes(65000), "1");

  setLocale("zh-CN");
  assert.equal(relativeTime(now - 5 * 60000, now), "5 分钟前");
  assert.equal(relativeTime(now + 2 * 3600000, now), "2 小时后");
  assert.equal(relativeTime(now - 3 * 86400000, now), "3 天前");
  assert.equal(relativeTime(now - 10000, now), "刚刚");
  assert.equal(relativeTime(NaN, now), "未知");
  assert.equal(duration(65000), "1分5秒");
  assert.equal(duration(3720000), "1小时2分");
  assert.equal(duration(45000), "45秒");
  assert.equal(primeMinutes(3600000), "60分");
  assert.equal(minutes(65000), "1");
});

test("dates and times follow the active locale without changing their values", () => {
  const timestamp = new Date(2020, 0, 2, 14, 30, 0).getTime();
  setLocale("en");
  assert.equal(clockTime(timestamp), "14:30");
  assert.match(dateTime(timestamp), /Jan/);
  assert.equal(dateLabel(now, now), "Today");
  assert.equal(dateLabel(now - 86400000, now), "Yesterday");
  assert.equal(dateLabel(NaN), "Unknown date");
  assert.equal(dateTime(NaN), "Unknown time");

  setLocale("zh-CN");
  assert.equal(clockTime(timestamp), "14:30");
  assert.match(dateTime(timestamp), /年/);
  assert.equal(dateLabel(now, now), "今天");
  assert.equal(dateLabel(now - 86400000, now), "昨天");
  assert.equal(dateLabel(NaN), "未知日期");
  assert.equal(dateTime(NaN), "未知时间");
});

test("unknown evidence falls back to raw text rather than inventing a label", () => {
  setLocale("zh-CN");
  assert.equal(eventLabel("future_kind"), "future_kind");
  assert.equal(sourceLabel("future_source"), "future_source");
  assert.equal(eventLabel(""), "活动");
  assert.equal(sourceLabel(null), "未知");
  assert.equal(reasonLabel("future_reason"), "已从队列移除");
  assert.equal(outcomeLabel("future_outcome"), "future outcome");
});
