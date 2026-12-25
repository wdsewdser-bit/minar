// The part of node:crypto that scripts use.
class GuestHash {
  constructor(id) {
    this._id = id;
  }
  update(data, inputEncoding) {
    let isB64 = false;
    let payload;
    if (typeof data === "string") {
      payload = data;
    } else if (
      _ArrayBuffer.isView(data) ||
      data instanceof _ArrayBuffer ||
      (_SharedArrayBuffer && data instanceof _SharedArrayBuffer)
    ) {
      isB64 = true;
      payload = bytesToBase64(viewToBytes(data));
    } else {
      throw new _TypeError(
        'The "data" argument must be of type string or an instance of Buffer, TypedArray, or DataView',
      );
    }
    unwrapBridgeJson(bridge("cryptoOp", "update", this._id, payload, _JSON_stringify({ isB64, enc: inputEncoding })));
    return this;
  }
  digest(encoding) {
    const res = unwrapBridgeJson(
      bridge("cryptoOp", "digest", this._id, encoding === undefined ? undefined : _String(encoding)),
    );
    if (res.isB64) {
      const u8 = base64ToBytes(res.value);
      return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
    }
    return res.value;
  }
  copy() {
    const res = unwrapBridgeJson(bridge("cryptoOp", "copy", this._id));
    return new GuestHash(res.id);
  }
}

class GuestHmac {
  constructor(id) {
    this._id = id;
  }
  update(data, inputEncoding) {
    let isB64 = false;
    let payload;
    if (typeof data === "string") {
      payload = data;
    } else if (
      _ArrayBuffer.isView(data) ||
      data instanceof _ArrayBuffer ||
      (_SharedArrayBuffer && data instanceof _SharedArrayBuffer)
    ) {
      isB64 = true;
      payload = bytesToBase64(viewToBytes(data));
    } else {
      throw new _TypeError(
        'The "data" argument must be of type string or an instance of Buffer, TypedArray, or DataView',
      );
    }
    unwrapBridgeJson(bridge("cryptoOp", "update", this._id, payload, _JSON_stringify({ isB64, enc: inputEncoding })));
    return this;
  }
  digest(encoding) {
    const res = unwrapBridgeJson(
      bridge("cryptoOp", "digest", this._id, encoding === undefined ? undefined : _String(encoding)),
    );
    if (res.isB64) {
      const u8 = base64ToBytes(res.value);
      return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
    }
    return res.value;
  }
}

const guestCrypto = {
  createHash: function createHash(algorithm) {
    const res = unwrapBridgeJson(bridge("cryptoOp", "createHash", _String(algorithm)));
    return new GuestHash(res.id);
  },
  createHmac: function createHmac(algorithm, key) {
    let isB64 = false;
    let keyVal;
    if (typeof key === "string") {
      keyVal = key;
    } else if (
      _ArrayBuffer.isView(key) ||
      key instanceof _ArrayBuffer ||
      (_SharedArrayBuffer && key instanceof _SharedArrayBuffer)
    ) {
      isB64 = true;
      keyVal = bytesToBase64(viewToBytes(key));
    } else {
      throw new _TypeError(
        'The "key" argument must be of type string or an instance of Buffer, TypedArray, or DataView',
      );
    }
    const res = unwrapBridgeJson(bridge("cryptoOp", "createHmac", _String(algorithm), keyVal, isB64));
    return new GuestHmac(res.id);
  },
  randomUUID: function randomUUID() {
    return unwrapBridgeJson(bridge("cryptoOp", "randomUUID")).value;
  },
  randomBytes: function randomBytes(size) {
    const res = unwrapBridgeJson(bridge("cryptoOp", "randomBytes", _Number(size)));
    const u8 = base64ToBytes(res.b64);
    return new GuestBuffer(u8.buffer, u8.byteOffset, u8.byteLength);
  },
  randomInt: function randomInt(min, max) {
    const hasMax = max !== undefined;
    return unwrapBridgeJson(bridge("cryptoOp", "randomInt", _Number(min), hasMax, hasMax ? _Number(max) : 0)).value;
  },
  timingSafeEqual: function timingSafeEqual(a, b) {
    const b64A = bytesToBase64(viewToBytes(a));
    const b64B = bytesToBase64(viewToBytes(b));
    return unwrapBridgeJson(bridge("cryptoOp", "timingSafeEqual", b64A, b64B)).value;
  },
  getHashes: function getHashes() {
    return unwrapBridgeJson(bridge("cryptoOp", "getHashes")).value;
  },
  getRandomValues: function getRandomValues(typedArray) {
    const isIntTypedArray =
      typedArray instanceof _Int8Array ||
      typedArray instanceof _Uint8Array ||
      typedArray instanceof _Uint8ClampedArray ||
      typedArray instanceof _Int16Array ||
      typedArray instanceof _Uint16Array ||
      typedArray instanceof _Int32Array ||
      typedArray instanceof _Uint32Array ||
      (_BigInt64Array && typedArray instanceof _BigInt64Array) ||
      (_BigUint64Array && typedArray instanceof _BigUint64Array);
    if (!isIntTypedArray) {
      const err = new _Error("The data argument must be an integer-type TypedArray");
      err.name = "TypeMismatchError";
      throw err;
    }
    if (typedArray.byteLength > 65536) {
      const err = new _Error("The requested length exceeds 65,536 bytes");
      err.name = "QuotaExceededError";
      err.code = 22;
      throw err;
    }
    if (typedArray.byteLength > 0) {
      const res = unwrapBridgeJson(bridge("cryptoOp", "randomBytes", typedArray.byteLength));
      const bytes = base64ToBytes(res.b64);
      new _Uint8Array(typedArray.buffer, typedArray.byteOffset, typedArray.byteLength).set(bytes);
    }
    return typedArray;
  },
  subtle: (function () {
    const SUBTLE_ALGS = {
      "SHA-1": "sha1",
      "SHA-256": "sha256",
      "SHA-384": "sha384",
      "SHA-512": "sha512",
    };
    function subtleUnsupported(method) {
      const err = makeCodedError(
        "CAPABILITY_UNSUPPORTED",
        "CAPABILITY_UNSUPPORTED: crypto.subtle." + method + " is not supported in run_code sandbox",
        _JSON_stringify({ method: "crypto.subtle." + method }),
      );
      err.name = "NotSupportedError";
      return _Promise.reject(err);
    }
    return {
      digest: function digest(algorithm, data) {
        return new _Promise((resolve, reject) => {
          try {
            const rawAlg =
              typeof algorithm === "string"
                ? algorithm
                : algorithm && typeof algorithm === "object" && typeof algorithm.name === "string"
                  ? algorithm.name
                  : null;
            if (!rawAlg) {
              throw new _TypeError("Invalid algorithm argument");
            }
            const nodeAlg = SUBTLE_ALGS[rawAlg.toUpperCase()];
            if (!nodeAlg) {
              const err = new _Error("Unrecognized or unsupported digest algorithm: " + rawAlg);
              err.name = "NotSupportedError";
              throw err;
            }
            const bytes = viewToBytes(data);
            const b64 = bytesToBase64(bytes);
            const res = unwrapBridgeJson(bridge("cryptoOp", "subtleDigest", nodeAlg, b64));
            const out = base64ToBytes(res.b64);
            resolve(out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength));
          } catch (err) {
            reject(err);
          }
        });
      },
      encrypt: function encrypt() {
        return subtleUnsupported("encrypt");
      },
      decrypt: function decrypt() {
        return subtleUnsupported("decrypt");
      },
      sign: function sign() {
        return subtleUnsupported("sign");
      },
      verify: function verify() {
        return subtleUnsupported("verify");
      },
      generateKey: function generateKey() {
        return subtleUnsupported("generateKey");
      },
      deriveKey: function deriveKey() {
        return subtleUnsupported("deriveKey");
      },
      deriveBits: function deriveBits() {
        return subtleUnsupported("deriveBits");
      },
      importKey: function importKey() {
        return subtleUnsupported("importKey");
      },
      exportKey: function exportKey() {
        return subtleUnsupported("exportKey");
      },
      wrapKey: function wrapKey() {
        return subtleUnsupported("wrapKey");
      },
      unwrapKey: function unwrapKey() {
        return subtleUnsupported("unwrapKey");
      },
    };
  })(),
};
