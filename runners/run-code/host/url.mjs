// URL and URLSearchParams for the script. Arguments come as text, and one that is missing is missing here too: what
// that means, and how it is refused, is up to node.
import { held, hold } from "../call.mjs";
import { answering, changing } from "./answer.mjs";

const holdUrl = (state, url) => ({ id: hold(state, url), paramsId: hold(state, url.searchParams) });

export const urlOperations = {
  urlNew: changing((state, ...args) => holdUrl(state, new URL(...args))),
  urlParse: changing((state, ...args) => {
    const url = URL.parse(...args);
    return url ? holdUrl(state, url) : {};
  }),
  urlCanParse: answering((_state, ...args) => ({ value: URL.canParse(...args) })),
  urlGet: answering((state, id, name) => ({ value: held(state, id)[name] })),
  urlSet: changing((state, id, name, value) => {
    held(state, id)[name] = value;
  }),

  paramsNew: changing((state, init) => ({ id: hold(state, new URLSearchParams(JSON.parse(init))) })),
  paramsRead: answering((state, id, method, ...args) => ({ value: held(state, id)[method](...args) })),
  paramsChange: changing((state, id, method, ...args) => {
    held(state, id)[method](...args);
  }),
  paramsEntry: answering((state, id, index) => held(state, id).entries().drop(index).next()),
};
