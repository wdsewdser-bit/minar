/** 旧 Cookie 探测不得覆盖较新的登录结果 / Stale cookie probes must not overwrite a newer login attempt. */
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
    throw new Error("配对凭据已提交，但登录 Cookie 未生效。请确认使用同一地址并允许本站 Cookie，再重新配对");
  return session;
}
