// Run: npm run test:unit
import { test } from "node:test"
import assert from "node:assert/strict"
import { beginLogin, tokensFromFragment, type NonceStore } from "../src/auth/login-nonce.ts"

function memoryStore(): NonceStore {
  const map = new Map<string, string>()
  return {
    getItem: (k) => map.get(k) ?? null,
    setItem: (k, v) => void map.set(k, v),
    removeItem: (k) => void map.delete(k),
  }
}

test("tokens from a login this browser started are accepted once", () => {
  const store = memoryStore()
  const url = beginLogin(store, () => "n0nce-0123456789abcdef")
  assert.equal(url, "/api/v1/auth/web/authorize?nonce=n0nce-0123456789abcdef")
  const hash = "access_token=A&refresh_token=R&expires_in=60&nonce=n0nce-0123456789abcdef"
  assert.deepEqual(tokensFromFragment(hash, store), {
    kind: "tokens",
    tokens: { access_token: "A", refresh_token: "R", expires_in: 60 },
  })
  // The nonce is single use.
  assert.equal(tokensFromFragment(hash, store).kind, "rejected")
})

test("tokens in a link this browser did not start are discarded", () => {
  const store = memoryStore()
  const hash = "access_token=ATTACKER&refresh_token=R"
  assert.equal(tokensFromFragment(hash, store).kind, "rejected")
  beginLogin(store, () => "mine-0123456789abcdef")
  assert.equal(
    tokensFromFragment(hash + "&nonce=theirs-0123456789abcdef", store).kind,
    "rejected",
  )
})

test("an OAuth error is reported without tokens", () => {
  const store = memoryStore()
  assert.deepEqual(tokensFromFragment("", store, "?error=access_denied"), {
    kind: "error",
    error: "access_denied",
  })
  assert.deepEqual(tokensFromFragment("", store), { kind: "none" })
})
