// URL and URLSearchParams for the script.
import { held, hold, requireMutable } from "../call.mjs";
import { answering } from "./answer.mjs";

const PARAMS_CHANGES = new Set(["append", "delete", "set", "sort"]);

const holdUrl = (state, url) => ({
  urlId: hold(state, state.urls, url),
  uspId: hold(state, state.urlSearchParams, url.searchParams),
});

export const urlOperations = {
  urlNew: answering((state, input, hasBase, base) => {
    requireMutable(state);
    return holdUrl(state, hasBase ? new URL(input, base) : new URL(input));
  }),
  urlCanParse: (_state, input, hasBase, base) => (hasBase ? URL.canParse(input, base) : URL.canParse(input)),
  urlParse: answering((state, input, hasBase, base) => {
    requireMutable(state);
    const url = hasBase ? URL.parse(input, base) : URL.parse(input);
    return url ? { found: true, ...holdUrl(state, url) } : { found: false };
  }),
  urlProp: answering((state, id, name, isWrite, value) => {
    if (isWrite) requireMutable(state);
    const url = held(state.urls, id, "URL");
    if (!isWrite) return { value: url[name] };
    url[name] = value;
    return {};
  }),
  uspNew: answering((state, kind, init) => {
    requireMutable(state);
    const params = kind === "empty" ? new URLSearchParams() : new URLSearchParams(JSON.parse(init));
    return { id: hold(state, state.urlSearchParams, params) };
  }),
  uspOp: answering((state, id, method, args) => {
    if (PARAMS_CHANGES.has(method)) requireMutable(state);
    const params = held(state.urlSearchParams, id, "URLSearchParams");
    if (method === "__size__") return { value: params.size };
    if (method === "__entries__") return { value: [...params.entries()] };
    return { value: params[method](...JSON.parse(args || "[]")) };
  }),
};
