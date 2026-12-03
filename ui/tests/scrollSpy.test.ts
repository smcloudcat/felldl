import { test } from "node:test";
import assert from "node:assert/strict";
import { pickActiveGroup } from "../src/scrollSpy.ts";

// 设置页滚动高亮的判定：取「最后一个顶部越过基准线」的分组。
// 以前这段逻辑写在 scroll 回调里，没有单测也说不清边界，顺手抽出来钉住。

const groups = [
  { id: "sg-download", top: 0 },
  { id: "sg-network", top: 600 },
  { id: "sg-integration", top: 1200 },
];

test("顶部还没滚过任何分组时用 fallback", () => {
  assert.equal(pickActiveGroup([], 72, "sg-download"), "sg-download");
  assert.equal(
    pickActiveGroup(
      [
        { id: "sg-download", top: 200 },
        { id: "sg-network", top: 800 },
      ],
      72,
      "sg-download",
    ),
    "sg-download",
  );
});

test("越过几个分组就取最后一个", () => {
  assert.equal(pickActiveGroup(groups, 72, "sg-download"), "sg-download");
  assert.equal(pickActiveGroup(groups, 599, "sg-download"), "sg-download");
  // 恰好压在基准线上算「已越过」，否则吸顶瞬间高亮会慢一拍
  assert.equal(pickActiveGroup(groups, 600, "sg-download"), "sg-network");
  assert.equal(pickActiveGroup(groups, 1300, "sg-download"), "sg-integration");
});

test("滚到底部时保持最后一个分组，不会回退", () => {
  assert.equal(pickActiveGroup(groups, 99999, "sg-download"), "sg-integration");
});

test("顺序由调用方决定，不按 top 重排", () => {
  // 吸顶元素可能让 top 出现倒挂，此时以 DOM 顺序的最后命中为准
  const weird = [
    { id: "a", top: 0 },
    { id: "b", top: 500 },
    { id: "c", top: 300 },
  ];
  assert.equal(pickActiveGroup(weird, 400, "a"), "c");
});
