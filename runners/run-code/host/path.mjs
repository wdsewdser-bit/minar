// node:path for the script.
import path from "node:path";
import { answering } from "./answer.mjs";

const infoOf = ({ sep, delimiter, matchesGlob }) => ({
  sep,
  delimiter,
  hasMatchesGlob: typeof matchesGlob === "function",
});

export const pathOperations = {
  pathInfo: () => JSON.stringify({ ...infoOf(path), posix: infoOf(path.posix), win32: infoOf(path.win32) }),
  pathCall: answering((_state, flavor, method, args) => {
    const target = flavor === "posix" ? path.posix : flavor === "win32" ? path.win32 : path;
    return { value: target[method](...JSON.parse(args || "[]")) };
  }),
};
