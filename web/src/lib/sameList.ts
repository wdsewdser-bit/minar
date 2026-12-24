/** For memos that build a new list on every change: readers only hear of it when a member changed. */
export const sameList = (a?: readonly unknown[], b?: readonly unknown[]): boolean =>
  a === b || (!!a && !!b && a.length === b.length && a.every((value, index) => value === b[index]));
