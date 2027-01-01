import { test } from "node:test";
import assert from "node:assert/strict";
import { randomBytes, createHash } from "node:crypto";
import { gzipSync } from "node:zlib";
import { createServer } from "node:http";
import { gateway } from "./gateway.mjs";

test("Confidential client with gzip Host", (t) => exercise(t, false));
test("Public client with S256 and rotating refresh tokens", (t) =>
  exercise(t, true));
async function exercise(t, publicClient) {
  const rand = () => randomBytes(32).toString("base64url");
  const origin = "https://gateway.invalid",
    redirect = "https://oauth-redirect.googleusercontent.com/r/test";
  const id = "test",
    secret = rand(),
    pat = "pmt_" + rand(),
    other = "pmt_" + rand(),
    planner = "pmt_" + rand(),
    admin = "pmt_" + rand();
  const config = { origin, redirect, id, prover: publicClient };
  assert.throws(() => gateway(config));
  assert.throws(() => gateway({ ...config, publicClient: true, secret }));
  const credentials = publicClient
    ? { client_id: id }
    : { client_id: id, client_secret: secret };
  const members = new Map([
    [pat, "alice"],
    [other, "bob"],
    [admin, "admin"],
    [planner, "planner"],
  ]);
  const tool = {
    name: "list_work",
    description: "List open nodes",
    inputSchema: {
      type: "object",
      properties: { view: { type: "string" } },
      required: ["view"],
    },
  };
  async function start(s) {
    await new Promise((resolve) => s.listen(0, "127.0.0.1", resolve));
    t.after(() => s.close());
    return "http://127.0.0.1:" + s.address().port;
  }
  const calls = [];
  const host = await start(
    createServer(async (req, res) => {
      const key = req.headers.authorization.slice(7);
      const member = members.get(key);
      if (!member) return res.writeHead(401).end();
      assert.match(req.headers["accept-encoding"], /gzip/);
      const respond = (x) =>
        res
          .writeHead(200, { "Content-Encoding": "gzip" })
          .end(gzipSync(JSON.stringify(x)));
      if (req.url === "/api/me/tokens") {
        const role =
          member === "admin" || member === "planner" ? member : "prover";
        return respond([
          {
            member_id: member,
            token_id: "pat_" + member,
            token_hint: key.slice(0, 6) + "…" + key.slice(-4),
            active: true,
            role,
            roles: [role],
          },
        ]);
      }
      assert.equal(req.url, "/mcp");
      let raw = "";
      for await (const chunk of req) raw += chunk;
      const { method, params } = JSON.parse(raw);
      if (method === "initialize")
        return respond({
          result: {
            protocolVersion: params.protocolVersion,
            serverInfo: { name: "ProofMesh", version: "4.5.2" },
          },
        });
      if (method === "tools/list")
        return respond({
          result: {
            tools: [
              tool,
              {
                name: "claim_node",
                inputSchema: { properties: { force_takeover: {} } },
              },
              { name: "save_checkpoint" },
              { name: "manage_task" },
              {
                name: "manage_lease",
                description: "Lease",
                inputSchema: { properties: {} },
              },
              {
                name: "get_verification_job",
                description: "Job",
                inputSchema: { properties: {} },
              },
            ],
          },
        });
      assert.equal(method, "tools/call");
      calls.push([member, params.name, params.arguments]);
      if (
        params.name === "manage_lease" &&
        params.arguments.action === "status"
      )
        return respond({
          result: {
            content: [
              {
                type: "text",
                text: JSON.stringify({ status: "LEASED", claimed_by: "alice" }),
              },
            ],
          },
        });
      return respond({ result: { content: [{ type: "text", text: member }] } });
    }),
  );
  const root = await start(
    gateway(
      publicClient ? { ...config, publicClient: true } : { ...config, secret },
      (url, options) => fetch(host + new URL(url).pathname, options),
    ),
  );
  const base = root + "/gemini";
  const get = (path) => fetch(base + path);
  const form = (path, data) =>
    fetch(base + path, {
      method: "POST",
      redirect: "manual",
      headers: { origin },
      body: new URLSearchParams(data),
    });
  const unauth = await get("/mcp");
  assert.equal(unauth.status, 401);
  assert.match(unauth.headers.get("www-authenticate"), /resource_metadata/);
  assert.equal(
    (
      await (
        await fetch(root + "/.well-known/oauth-protected-resource/gemini/mcp")
      ).json()
    ).resource,
    origin + "/gemini/mcp",
  );
  const as = await (
    await get("/.well-known/oauth-authorization-server")
  ).json();
  assert.equal(as.issuer, origin + "/gemini");
  assert.deepEqual(
    as.token_endpoint_auth_methods_supported,
    publicClient ? ["none"] : ["client_secret_basic", "client_secret_post"],
  );
  assert.deepEqual(
    as.revocation_endpoint_auth_methods_supported,
    publicClient ? ["none"] : ["client_secret_post"],
  );
  assert.deepEqual(as.code_challenge_methods_supported, ["S256"]);
  const verifier = rand();
  const q = {
    client_id: id,
    redirect_uri: redirect,
    response_type: "code",
    resource: origin + "/gemini/mcp",
    scope: "mcp.read",
    state: rand(),
    code_challenge_method: "S256",
    code_challenge: createHash("sha256").update(verifier).digest("base64url"),
  };
  const path = "/authorize?" + new URLSearchParams(q);
  assert.equal((await get(path)).status, 200);
  for (const invalid of [
    { client_id: "other" },
    { code_challenge: "" },
    { code_challenge_method: "" },
    { scope: "mcp.read mcp.checkpoint" },
  ])
    assert.equal(
      (await get("/authorize?" + new URLSearchParams({ ...q, ...invalid })))
        .status,
      400,
    );
  assert.equal((await get(path.replace("S256", "plain"))).status, 400);
  assert.equal(
    (
      await get(
        path.replace(
          encodeURIComponent(q.resource),
          encodeURIComponent("https://other.invalid"),
        ),
      )
    ).status,
    400,
  );
  assert.equal(
    (
      await get(
        "/authorize?" +
          new URLSearchParams({ ...q, redirect_uri: redirect + "x" }),
      )
    ).status,
    400,
  );
  assert.equal(
    (
      await fetch(base + path, {
        method: "POST",
        headers: { origin: "https://other.invalid" },
        body: new URLSearchParams({ pat }),
      })
    ).status,
    403,
  );
  assert.equal((await form(path, { pat: admin })).status, 403);
  assert.equal((await form(path, { pat: "pmt_" + rand() })).status, 403);
  assert.equal(
    (await get(path + "&scope=mcp.read+mcp.checkpoint")).status,
    400,
  );
  async function grant(
    credential = pat,
    persist = "no",
    endpoint = path,
    confirm = "no",
  ) {
    const r = await form(endpoint, { pat: credential, persist, confirm });
    assert.equal(r.status, 303);
    const u = new URL(r.headers.get("location"));
    assert.ok(u.searchParams.get("state") === q.state);
    return {
      grant_type: "authorization_code",
      ...credentials,
      resource: q.resource,
      redirect_uri: redirect,
      code: u.searchParams.get("code"),
      code_verifier: verifier,
    };
  }
  assert.equal(
    (await form("/token", { ...(await grant()), code_verifier: rand() }))
      .status,
    400,
  );
  const data = await grant();
  for (const invalid of [
    { client_secret: publicClient ? secret : "" },
    { client_id: "other" },
    { client_id: "" },
    { redirect_uri: redirect + "x" },
    { resource: "https://other.invalid" },
    { code_verifier: "" },
  ])
    assert.equal((await form("/token", { ...data, ...invalid })).status, 400);
  const opposite = await start(
    gateway(
      publicClient ? { ...config, secret } : { ...config, publicClient: true },
    ),
  );
  const foreign = await fetch(opposite + "/gemini/token", {
    method: "POST",
    body: new URLSearchParams({
      ...data,
      client_secret: publicClient ? secret : "",
    }),
  });
  assert.equal(foreign.status, 400);
  const r = await form("/token", data);
  assert.equal(r.status, 200);
  const token = await r.json();
  assert.ok(token.access_token && !token.refresh_token);
  assert.ok(!JSON.stringify(token).includes(pat));
  assert.equal((await form("/token", data)).status, 400);
  async function rpc(
    method,
    params = {},
    access = token.access_token,
    status = 200,
    id = 1,
  ) {
    const r = await fetch(base + "/mcp", {
      method: "POST",
      headers: {
        authorization: "Bearer " + access,
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
      },
      body: JSON.stringify({
        jsonrpc: "2.0",
        method,
        params,
        id: method === "notifications/initialized" ? undefined : id,
      }),
    });
    assert.equal(r.status, status);
    return r.status === 202 ? null : r.json();
  }
  const init = await rpc("initialize", { protocolVersion: "2025-11-25" });
  await rpc(
    "notifications/initialized",
    {},
    token.access_token,
    202,
    undefined,
  );
  assert.ok(init.result.capabilities.tools);
  assert.equal(init.result.protocolVersion, "2025-11-25");
  const aliases = [
    "get_submission_status",
    "get_lease_status",
    "list_my_leases",
  ];
  const listed = (await rpc("tools/list")).result.tools;
  assert.deepEqual(
    listed.map((t) => t.name),
    ["list_work", ...aliases],
  );
  assert.equal(listed[0].annotations.readOnlyHint, true);
  for (const t of listed.slice(1)) {
    assert.deepEqual(t.annotations, {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    });
    assert.equal(t.inputSchema.additionalProperties, false);
  }
  assert.equal(
    (await rpc("tools/call", { name: "save_checkpoint" })).error.code,
    -32602,
  );
  const { client_id, client_secret, ...exchange } = await grant(other);
  const bob = publicClient
    ? (
        await (
          await form("/token", { ...exchange, client_id, client_secret: "" })
        ).json()
      ).access_token
    : (
        await (
          await fetch(base + "/token", {
            method: "POST",
            headers: {
              authorization:
                "Basic " +
                Buffer.from(client_id + ":" + client_secret).toString("base64"),
            },
            body: new URLSearchParams(exchange),
          })
        ).json()
      ).access_token;
  assert.ok(bob && bob !== token.access_token);
  assert.equal(
    (
      await fetch(opposite + "/gemini/mcp", {
        headers: { authorization: "Bearer " + bob },
      })
    ).status,
    401,
  );
  const args = {
    name: "list_work",
    arguments: { view: "open_nodes", task_id: "fixture" },
  };
  const read = async (key) =>
    (await rpc("tools/call", args, key)).result.content[0].text;
  assert.deepEqual(await Promise.all([read(token.access_token), read(bob)]), [
    "alice",
    "bob",
  ]);
  assert.equal(calls.length, 2);
  const query = (name, args, key) =>
    rpc("tools/call", { name, arguments: args }, key);
  const submission = {
    operation: "verify_draft",
    node_id: "fixture",
    lease_epoch: 1,
    submission_id: "draft-1",
  };
  const node = { node_id: "fixture" };
  await query(aliases[0], submission);
  await query(aliases[1], node);
  await query(aliases[2], {}, bob);
  assert.deepEqual(calls.slice(2), [
    ["alice", "get_verification_job", submission],
    ["alice", "manage_lease", { action: "status", ...node, agent_id: "alice" }],
    ["bob", "manage_lease", { action: "list" }],
  ]);
  assert.equal((await query(aliases[1], node, bob)).error.code, -32003);
  const previous = calls.length;
  for (const [name, params] of [
    [aliases[0], { ...submission, job_id: "x" }],
    [aliases[0], { ...submission, submission_id: "" }],
    [aliases[0], { ...submission, lease_epoch: 0 }],
    [aliases[1], { ...node, action: "renew" }],
    [aliases[2], { member_id: "alice" }],
    ["get_verification_job", { job_id: "x" }],
  ])
    assert.equal((await query(name, params, bob)).error.code, -32602);
  assert.equal(calls.length, previous);

  await rpc("tools/list", {}, pat, 401);
  const link = await (await form("/token", await grant(pat, "yes"))).json();
  assert.ok(link.refresh_token);
  const renew = {
    grant_type: "refresh_token",
    ...credentials,
    refresh_token: link.refresh_token,
  };
  assert.equal(
    (await form("/token", { ...renew, resource: "https://other.invalid" }))
      .status,
    400,
  );
  assert.equal(
    (await form("/token", { ...renew, scope: "mcp.checkpoint" })).status,
    400,
  );
  assert.equal(
    (
      await form("/token", {
        ...renew,
        client_secret: publicClient ? secret : "",
      })
    ).status,
    400,
  );
  assert.equal(
    (await form("/token", { ...renew, client_id: "other" })).status,
    400,
  );
  assert.equal(
    (await form("/token", { ...renew, refresh_token: token.access_token }))
      .status,
    400,
  );
  assert.equal(
    (await form("/token", { ...renew, scope: "mcp.read mcp.checkpoint" }))
      .status,
    400,
  );
  await rpc("tools/list", {}, link.refresh_token, 401);
  for (let n = 0; n < 2; n++) {
    const renewed = await (await form("/token", renew)).json();
    assert.ok(renewed.access_token);
    if (publicClient) {
      assert.ok(
        renewed.refresh_token && renewed.refresh_token !== renew.refresh_token,
      );
      renew.refresh_token = renewed.refresh_token;
    } else assert.ok(!renewed.refresh_token);
    assert.equal(await read(renewed.access_token), "alice");
  }
  if (publicClient) {
    assert.equal(
      (await form("/token", { ...renew, refresh_token: link.refresh_token }))
        .status,
      400,
    );
    await rpc("tools/list", {}, link.access_token, 401);
    assert.equal((await form("/token", renew)).status, 400);
    const extra = await (await form("/token", await grant(pat, "yes"))).json();
    renew.refresh_token = extra.refresh_token;
    assert.ok(renew.refresh_token);
  }
  assert.equal(
    (
      await form("/revoke", {
        ...credentials,
        client_id: "other",
        token: renew.refresh_token,
      })
    ).status,
    400,
  );
  assert.equal(
    (await form("/revoke", { ...credentials, token: renew.refresh_token }))
      .status,
    200,
  );
  assert.equal((await form("/token", renew)).status, 400);
  await rpc("tools/list", {}, link.access_token, 401);
  assert.equal(await read(token.access_token), "alice");
  const revoke = {
    ...credentials,
    token: token.access_token,
  };
  assert.equal(
    (await form("/revoke", { ...revoke, client_secret: rand() })).status,
    400,
  );
  assert.equal((await form("/revoke", revoke)).status, 200);
  await rpc("tools/list", {}, token.access_token, 401);
  assert.equal(await read(bob), "bob");
  const proPath =
    "/authorize?" + new URLSearchParams({ ...q, scope: "mcp.prover mcp.read" });
  assert.equal((await get(proPath)).status, publicClient ? 200 : 400);
  if (publicClient) {
    assert.match(
      unauth.headers.get("www-authenticate"),
      /scope="mcp.read mcp.prover"/,
    );
    assert.deepEqual(as.scopes_supported, ["mcp.read", "mcp.prover"]);
    assert.equal(
      (await form(proPath, { pat: planner, confirm: "yes" })).status,
      403,
    );
    const without = await (
      await form("/token", await grant(pat, "no", proPath))
    ).json();
    assert.equal(without.scope, "mcp.read");
    const claim = { name: "claim_node", arguments: { node_id: "fixture" } };
    assert.equal(
      (await rpc("tools/call", claim, without.access_token)).error.code,
      -32602,
    );
    const issued = await grant(pat, "yes", proPath, "yes");
    assert.equal(
      (await form("/token", { ...issued, scope: "mcp.read" })).status,
      400,
    );
    const pro = await (
      await form("/token", { ...issued, scope: "mcp.read mcp.prover" })
    ).json();
    const info = (await rpc("tools/list", {}, pro.access_token)).result.tools;
    assert.deepEqual(
      info.map((t) => t.name),
      [
        "list_work",
        "claim_node",
        "save_checkpoint",
        "manage_lease",
        "get_verification_job",
        ...aliases,
      ],
    );
    assert.ok(
      info
        .slice(1, -aliases.length)
        .every(
          ({ annotations: a }) =>
            a.destructiveHint && a.openWorldHint && !a.readOnlyHint,
        ),
    );
    assert.equal(
      (await rpc("tools/call", claim, pro.access_token)).result.content[0].text,
      "alice",
    );
    assert.equal(
      (
        await query(
          aliases[0],
          { ...submission, job_id: "x" },
          pro.access_token,
        )
      ).error.code,
      -32602,
    );
    assert.equal(
      (await query(aliases[2], { action: "renew", ...node }, pro.access_token))
        .error.code,
      -32602,
    );
    const reduced = await (
      await form("/token", {
        ...renew,
        scope: "mcp.read",
        refresh_token: pro.refresh_token,
      })
    ).json();
    assert.equal(
      (await rpc("tools/call", claim, reduced.access_token)).error.code,
      -32602,
    );
    assert.equal(
      (
        await form("/token", {
          ...renew,
          scope: "mcp.read mcp.prover",
          refresh_token: reduced.refresh_token,
        })
      ).status,
      400,
    );
  }
  members.delete(other);
  await rpc("tools/list", {}, bob, 401);
}
