// The same unauthenticated checks run on loopback and through the staging edge.
import assert from "node:assert/strict";

const origin = process.env.ORIGIN;
const base = process.argv[2] ?? "http://127.0.0.1:8787";
const issuer = origin + "/gemini";
const metadata = "/.well-known/oauth-protected-resource/gemini/mcp";
const request = (path, method = "GET") =>
  fetch(base + path, { method, redirect: "error", signal: AbortSignal.timeout(4000) });
async function discover(path) {
  const response = await request(path);
  assert.equal(response.status, 200);
  return response.json();
}
const resource = await discover(metadata);
assert.equal(resource.resource, issuer + "/mcp");
assert.deepEqual(resource.authorization_servers, [issuer]);
for (const path of ["/.well-known/oauth-authorization-server/gemini", "/gemini/.well-known/oauth-authorization-server"]) {
  const auth = await discover(path);
  assert.equal(auth.issuer, issuer);
  assert.deepEqual(auth.code_challenge_methods_supported, ["S256"]);
}
const refused = await request("/gemini/mcp", "POST");
assert.equal(refused.status, 401);
assert.ok(refused.headers.get("www-authenticate")?.includes(origin + metadata));
