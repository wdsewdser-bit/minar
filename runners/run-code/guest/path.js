// node:path. Its functions run on the host: they take and give only text and plain objects.
const { native, functions: PATH_FUNCTIONS } = _JSON_parse(bridge("pathInfo"));
const guestPaths = {
  posix: { sep: "/", delimiter: ":" },
  win32: { sep: "\\", delimiter: ";" },
};
for (const flavor of _Object_keys(guestPaths)) {
  const namespace = guestPaths[flavor];
  for (const name of PATH_FUNCTIONS) {
    // JSON has no undefined: each argument is a list of its own, which is then empty.
    const call = (...args) => {
      const lists = args.map((arg) => (arg === undefined ? [] : [arg]));
      return ask("pathCall", flavor, name, _JSON_stringify(lists)).value;
    };
    namespace[name] = _Object.defineProperty(call, "name", { value: name });
  }
  _Object.assign(namespace, guestPaths);
}
const guestPath = guestPaths[native];
