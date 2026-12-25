// node:path for the script.
import path from "node:path";
import { answering } from "./answer.mjs";

const functions = Object.keys(path).filter((name) => typeof path[name] === "function");

export const pathOperations = {
  pathInfo: () => JSON.stringify({ native: path === path.win32 ? "win32" : "posix", functions }),
  // Each argument is a list of its own, empty for undefined.
  pathCall: answering((_state, flavor, name, args) => ({
    value: path[flavor][name](...JSON.parse(args).map(([arg]) => arg)),
  })),
};
