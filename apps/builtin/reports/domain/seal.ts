/**
 * Seals what a Record says about Nodes its other readers may not read.
 *
 * Follows live in the default Node, so all of its readers can read them, also
 * someone who just lost another Node. Aidash gives this app one key per person
 * (`me.appKey`), and only while it acts for that person. A sealed text shows
 * others neither names, IDs nor values, only that it changed.
 */

const IV_BYTES = 12;
/** Texts are padded to this step, so a length says little about the content. */
const PAD_BYTES = 1024;

export interface Seal {
  /** `purpose` keeps one sealed field from standing in for another. */
  close(purpose: string, value: unknown): Promise<string>;
  /** Null when this key did not seal `text` for `purpose`. */
  open(purpose: string, text: unknown): Promise<unknown>;
}

function toBase64Url(bytes: Uint8Array): string {
  let text = "";
  for (const byte of bytes) text += String.fromCharCode(byte);
  return btoa(text)
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replaceAll("=", "");
}

function fromBase64Url(text: string): Uint8Array<ArrayBuffer> {
  const raw = atob(text.replaceAll("-", "+").replaceAll("_", "/"));
  return Uint8Array.from(raw, (char) => char.charCodeAt(0));
}

export async function sealOf(appKey: string): Promise<Seal> {
  const key = await crypto.subtle.importKey(
    "raw",
    fromBase64Url(appKey),
    "AES-GCM",
    false,
    ["encrypt", "decrypt"],
  );
  const params = (iv: Uint8Array<ArrayBuffer>, purpose: string) => ({
    name: "AES-GCM",
    iv,
    additionalData: new TextEncoder().encode(purpose),
  });
  return {
    async close(purpose, value) {
      const plain = new TextEncoder().encode(JSON.stringify(value));
      const padded = new Uint8Array(
        Math.ceil(plain.length / PAD_BYTES) * PAD_BYTES,
      ).fill(0x20);
      padded.set(plain);
      const iv = crypto.getRandomValues(new Uint8Array(IV_BYTES));
      const sealed = new Uint8Array(
        await crypto.subtle.encrypt(params(iv, purpose), key, padded),
      );
      const joined = new Uint8Array(iv.length + sealed.length);
      joined.set(iv);
      joined.set(sealed, iv.length);
      return toBase64Url(joined);
    },
    async open(purpose, text) {
      if (typeof text !== "string") return null;
      try {
        const joined = fromBase64Url(text);
        const plain = await crypto.subtle.decrypt(
          params(joined.slice(0, IV_BYTES), purpose),
          key,
          joined.slice(IV_BYTES),
        );
        return JSON.parse(new TextDecoder().decode(plain));
      } catch {
        return null;
      }
    },
  };
}
