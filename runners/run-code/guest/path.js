// node:path.
function makePathNamespace(ns, info) {
  function call(method, args) {
    const res = unwrapBridgeJson(bridge("pathCall", ns, method, _JSON_stringify(args)));
    return res.value;
  }
  const obj = {
    sep: info.sep,
    delimiter: info.delimiter,
    basename: function basename(p, suffix) {
      return call("basename", suffix === undefined ? [p] : [p, suffix]);
    },
    dirname: function dirname(p) {
      return call("dirname", [p]);
    },
    extname: function extname(p) {
      return call("extname", [p]);
    },
    format: function format(pathObj) {
      return call("format", [pathObj]);
    },
    isAbsolute: function isAbsolute(p) {
      return call("isAbsolute", [p]);
    },
    join: function join(...paths) {
      return call("join", paths);
    },
    normalize: function normalize(p) {
      return call("normalize", [p]);
    },
    parse: function parse(p) {
      return call("parse", [p]);
    },
    relative: function relative(from, to) {
      return call("relative", [from, to]);
    },
    resolve: function resolve(...paths) {
      return call("resolve", paths);
    },
    toNamespacedPath: function toNamespacedPath(p) {
      return call("toNamespacedPath", [p]);
    },
  };
  if (info.hasMatchesGlob) {
    obj.matchesGlob = function matchesGlob(p, pattern) {
      return call("matchesGlob", [p, pattern]);
    };
  }
  return obj;
}

const pathMeta = _JSON_parse(bridge("pathInfo"));
const guestPathPosix = makePathNamespace("posix", pathMeta.posix);
const guestPathWin32 = makePathNamespace("win32", pathMeta.win32);
guestPathPosix.posix = guestPathPosix;
guestPathPosix.win32 = guestPathWin32;
guestPathWin32.posix = guestPathPosix;
guestPathWin32.win32 = guestPathWin32;
const guestPath = makePathNamespace("default", pathMeta);
guestPath.posix = guestPathPosix;
guestPath.win32 = guestPathWin32;
