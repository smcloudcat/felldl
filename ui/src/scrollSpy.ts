/**
 * 设置页「滚动高亮」的纯计算部分。
 *
 * 抽出来的原因：真机上这里掉帧，DOM 读写方式要改，判定规则本身也要能单测。
 * 组件现在只负责「取一次元素的 top 值」，谁该高亮由这里决定。
 */

export interface GroupOffset {
  id: string;
  /** 该分组相对滚动容器顶部的距离（已含容器自身的 top） */
  top: number;
}

/**
 * 取「最后一个顶部已越过基准线」的分组；都不越线时用 fallback。
 *
 * 分组顺序按 DOM 自上而下给出，这里不排序：保持调用方的顺序语义，
 * 避免误把某个吸顶元素算成更靠后的分组。
 */
export function pickActiveGroup(
  groups: ReadonlyArray<GroupOffset>,
  line: number,
  fallback: string,
): string {
  let active = fallback;
  for (const g of groups) {
    if (g.top <= line) active = g.id;
  }
  return active;
}
