// Binds the tokens the server hands back in the URL fragment to a login
// this browser started. A link carrying someone else's tokens
// (`/admin/login#access_token=...`) would otherwise log the victim into the
// sender's account (login CSRF). The SPA keeps a random nonce in
// sessionStorage when it starts the login, the server returns it with the
// tokens, and tokens are accepted only when it matches; the nonce is used
// once.
import type { AuthTokens } from "../api/types"

const NONCE_KEY = "aeterna.admin.login_nonce"

export interface NonceStore {
  getItem(key: string): string | null
  setItem(key: string, value: string): void
  removeItem(key: string): void
}

export type FragmentResult =
  | { kind: "none" }
  | { kind: "tokens"; tokens: AuthTokens }
  | { kind: "rejected" }
  | { kind: "error"; error: string }

function randomNonce(): string {
  const bytes = new Uint8Array(24)
  crypto.getRandomValues(bytes)
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("")
}

/** Start a login: keep a fresh nonce and return the URL to go to. */
export function beginLogin(store: NonceStore, nonce: () => string = randomNonce): string {
  const value = nonce()
  store.setItem(NONCE_KEY, value)
  return `/api/v1/auth/web/authorize?nonce=${encodeURIComponent(value)}`
}

/**
 * The outcome of a return to the login page: tokens only when the fragment
 * carries the nonce this browser stored (which is then forgotten).
 */
export function tokensFromFragment(
  hash: string,
  store: NonceStore,
  search = "",
): FragmentResult {
  const params = new URLSearchParams(hash.startsWith("#") ? hash.slice(1) : hash)
  const accessToken = params.get("access_token")
  const refreshToken = params.get("refresh_token")
  if (accessToken || refreshToken) {
    const expected = store.getItem(NONCE_KEY)
    store.removeItem(NONCE_KEY)
    const nonce = params.get("nonce")
    if (!accessToken || !refreshToken || !expected || !nonce || nonce !== expected) {
      return { kind: "rejected" }
    }
    const expiresIn = params.get("expires_in")
    return {
      kind: "tokens",
      tokens: {
        access_token: accessToken,
        refresh_token: refreshToken,
        expires_in: expiresIn ? parseInt(expiresIn, 10) : 3600,
      },
    }
  }
  const error = new URLSearchParams(search).get("error") ?? params.get("error")
  return error ? { kind: "error", error } : { kind: "none" }
}
