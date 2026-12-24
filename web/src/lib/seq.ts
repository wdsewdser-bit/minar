// Sequence numbers come as decimal strings, because they can pass the range in which a number is exact.

/** Digits without leading zeros: the longer one is the bigger one. Called for every event, so without a regular expression. */
function isCanonical(s: string): boolean {
  if (s.length > 1 && s.charCodeAt(0) === 48) return false;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 48 || c > 57) return false;
  }
  return s.length > 0;
}
const toBigInt = (s: string) => (/^\d+$/.test(s) ? BigInt(s) : 0n);

/** Negative when `a` comes before `b`. A missing number counts as 0: before everything. */
export function compareSeq(a: string | null | undefined, b: string | null | undefined): number {
  const left = a || "0";
  const right = b || "0";
  if (left === right) return 0;
  if (isCanonical(left) && isCanonical(right)) {
    if (left.length !== right.length) return left.length < right.length ? -1 : 1;
    return left < right ? -1 : 1;
  }
  const difference = toBigInt(left) - toBigInt(right);
  return difference < 0n ? -1 : difference > 0n ? 1 : 0;
}

export const laterSeq = (a: string, b: string): string => (compareSeq(a, b) > 0 ? a : b);
