import { laterSeq } from "../lib/seq.ts";

/** Subscription delivery may lag a successful mutation acknowledgement. Never reuse an older CAS seq. */
export class SessionRevisions {
  private accepted = new Map<string, string>();
  next(id: string, observed: string) {
    return laterSeq(this.accepted.get(id) ?? "0", observed);
  }
  acknowledge(id: string, seq: string) {
    this.accepted.set(id, this.next(id, seq));
  }
}
