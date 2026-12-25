import { t } from "../../i18n/translate.ts";
/** Stale cookie probes must not overwrite a newer login attempt. */
export class AuthGeneration {
  private version = 0;
  begin() {
    return ++this.version;
  }
  current() {
    return this.version;
  }
  isCurrent(version: number) {
    return version === this.version;
  }
}

export function requireCookie<T>(session: T | null): T {
  if (!session)
    throw new Error(
      t(
        "The pairing was accepted, but the browser did not keep the login cookie. Use the same address, allow cookies for this site, then pair again",
      ),
    );
  return session;
}
