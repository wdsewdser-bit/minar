// The part of node:crypto that scripts use.

/** Text, or the bytes of a view as base64; and whether it is the latter. */
function cryptoContent(value, name) {
  if (typeof value === "string") return [value, false];
  if (_ArrayBuffer.isView(value)) return [bytesToBase64(viewToBytes(value)), true];
  throw new _TypeError(
    `The "${name}" argument must be of type string or an instance of Buffer, TypedArray, or DataView`,
  );
}

/** A Hash or a Hmac, which the host keeps. */
const GuestHash = class Hash {
  #id;

  constructor(id) {
    this.#id = id;
  }
  update(data, encoding) {
    ask("hashUpdate", this.#id, ...cryptoContent(data, "data"), encoding && `${encoding}`);
    return this;
  }
  digest(encoding) {
    const { value, b64 } = ask("hashDigest", this.#id, encoding && `${encoding}`);
    return value ?? asBuffer(base64ToBytes(b64));
  }
  copy(options) {
    return new GuestHash(ask("hashCopy", this.#id, _JSON_stringify(options)).id);
  }
};

function refuseCallback(name, callback) {
  if (callback !== undefined) {
    throw new _TypeError(`crypto.${name} takes no callback in run_code: it returns its result`);
  }
}

const SUBTLE_HASHES = new _Map([
  ["SHA-1", "sha1"],
  ["SHA-256", "sha256"],
  ["SHA-384", "sha384"],
  ["SHA-512", "sha512"],
]);

const guestCrypto = {
  createHash: (algorithm, options) =>
    new GuestHash(ask("hashNew", primitiveOf(algorithm), _JSON_stringify(options)).id),
  createHmac(algorithm, key, options) {
    const content = cryptoContent(isAnyArrayBuffer(key) ? viewToBytes(key) : key, "key");
    return new GuestHash(ask("hmacNew", primitiveOf(algorithm), ...content, _JSON_stringify(options)).id);
  },
  randomUUID: () => ask("randomUUID").value,
  randomBytes(size, callback) {
    refuseCallback("randomBytes", callback);
    return asBuffer(base64ToBytes(ask("randomBytes", primitiveOf(size)).b64));
  },
  randomInt(min, max, callback) {
    refuseCallback("randomInt", typeof max === "function" ? max : callback);
    return ask("randomInt", primitiveOf(min), primitiveOf(max)).value;
  },
  timingSafeEqual: (a, b) => ask("timingSafeEqual", bytesToBase64(viewToBytes(a)), bytesToBase64(viewToBytes(b))).value,
  getHashes: () => ask("getHashes").value,
  getRandomValues(array) {
    if (!_ArrayBuffer.isView(array)) throw new _TypeError('The "array" argument must be an integer-type TypedArray');
    // The name of a typed array of integers has "int" in it, whatever its size.
    if (!/int/i.test(array[_Symbol.toStringTag])) {
      throw errorNamed("TypeMismatchError", "The data argument must be an integer-type TypedArray", 17);
    }
    if (array.byteLength > 65536) {
      throw errorNamed("QuotaExceededError", "The requested length exceeds 65,536 bytes", 22);
    }
    viewToBytes(array).set(base64ToBytes(ask("randomBytes", array.byteLength).b64));
    return array;
  },
  subtle: {
    async digest(algorithm, data) {
      const isObject = algorithm === _Object(algorithm);
      if (isObject && algorithm.name === undefined) {
        throw new _TypeError('The "algorithm" argument must have a name');
      }
      const name = `${isObject ? algorithm.name : algorithm}`;
      const hash = SUBTLE_HASHES.get(name.toUpperCase());
      if (!hash) {
        throw errorNamed("NotSupportedError", `Unrecognized or unsupported digest algorithm: ${name}`, 9);
      }
      return base64ToBytes(ask("subtleDigest", hash, bytesToBase64(viewToBytes(data))).b64).buffer;
    },
  },
};

for (const name of [
  "encrypt",
  "decrypt",
  "sign",
  "verify",
  "generateKey",
  "deriveKey",
  "deriveBits",
  "importKey",
  "exportKey",
  "wrapKey",
  "unwrapKey",
]) {
  const method = `crypto.subtle.${name}`;
  guestCrypto.subtle[name] = async () => {
    const message = `CAPABILITY_UNSUPPORTED: ${method} is not supported in run_code sandbox`;
    const err = makeCodedError("CAPABILITY_UNSUPPORTED", message, { method });
    err.name = "NotSupportedError";
    throw err;
  };
}
