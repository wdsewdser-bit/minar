import { createSignal } from "solid-js";

/** Independently writable fields (model overrides, subscription preferences).
 * Store only the last change per field; successful writes leave the retry set. */
type Field = boolean | string | number | null;

export function createFieldDrafts() {
  const [changes, setChanges] = createSignal<Record<string, SaveItem & { value: Field }>>({});
  const read = <T extends Field>(key: string, saved: T): T => {
    const entry = changes()[key];
    return entry ? (entry.value as T) : saved;
  };
  const edit = (
    key: string,
    label: string,
    saved: Field,
    value: Field,
    persist: () => Promise<unknown>,
    describeError?: SaveItem["describeError"],
  ) => {
    const item = {
      key,
      label,
      value,
      describeError,
      run: async () => {
        await persist();
        if (changes()[key] !== item) return;
        const { [key]: _, ...rest } = changes();
        setChanges(rest);
      },
    };
    const next = { ...changes() };
    if (saved === value) delete next[key];
    else next[key] = item;
    setChanges(next);
  };
  const saveItems = (): SaveItem[] => Object.values(changes());
  return {
    read,
    edit,
    dirtyLabels: () => saveItems().map((item) => item.label),
    saveItems,
    discard: () => setChanges({}),
  };
}

export type FieldDrafts = ReturnType<typeof createFieldDrafts>;

/**
 * 设置页的统一保存不是事务：决策、档位、功能、供应商各走独立接口，逐项执行逐项报告 /
 * The save bar is not atomic: each dirty section calls its own RPC and reports on its own.
 */
export interface SaveItem {
  key: string;
  label: string;
  run: () => Promise<string | void>;
  /** 失败文案改写，例如密钥相关错误不回显原文 / Rewrite failures, e.g. never echo secrets. */
  describeError?: (err: unknown) => string;
}
