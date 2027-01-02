import { createServer } from "node:http";
import { readFileSync } from "node:fs";
import { timingSafeEqual } from "node:crypto";
import OAuth from "@node-oauth/oauth2-server";

const scope = "mcp.read";
const reads = ["list_work", "inspect_task", "search_knowledge"];
const writeScope = "mcp.checkpoint";
const proverScope = "mcp.prover";
const proverWrites = [
  "claim_node",
  "manage_lease",
  "get_verification_job",
  "save_checkpoint",
  "submit_proof",
  "report_failure",
  "decompose_node",
];

// These aliases never forward caller-provided action, job_id or identity fields.
const operations = [
  "verify_draft",
  "submit_proof",
  "submit_skeleton",
  "submit_refinement",
];
const nodeId = { type: "string", pattern: "\\S" };
const readAliases = [
  {
    name: "get_submission_status",
    target: "get_verification_job",
    description:
      "Read your submission by its original key without polling or settling it. Use verify_draft for drafts and submit_proof for final proofs.",
    properties: {
      operation: { type: "string", enum: operations },
      node_id: nodeId,
      lease_epoch: { type: "integer", minimum: 1, maximum: 2147483647 },
      submission_id: { type: "string", pattern: "^[A-Za-z0-9_.-]{1,96}$" },
    },
  },
  {
    name: "get_lease_status",
    target: "manage_lease",
    description:
      "Read the lease status of one node without renewing it. Other members' active leases are private.",
    properties: { node_id: nodeId },
  },
  {
    name: "list_my_leases",
    target: "manage_lease",
    description:
      "List your active leases and their remaining time without renewing them.",
    properties: {},
  },
];
function describeAlias({ name, description, properties }) {
  return {
    name,
    description,
    inputSchema: {
      type: "object",
      properties,
      required: Object.keys(properties),
      additionalProperties: false,
    },
    annotations: {
      readOnlyHint: true,
      destructiveHint: false,
      idempotentHint: true,
      openWorldHint: false,
    },
  };
}
function readArgs(alias, args, member) {
  const keys = Object.keys(alias.properties);
  if (
    keys.length !== Object.keys(args).length ||
    !keys.every((k) => Object.hasOwn(args, k))
  )
    return null;
  if (alias.name === "list_my_leases") return { action: "list" };
  const { node_id, operation, lease_epoch, submission_id } = args;
  if (typeof node_id !== "string" || !node_id.trim()) return null;
  // Without an explicit agent the Host looks up the current holder's latest attempt.
  if (alias.name === "get_lease_status")
    return { action: "status", node_id, agent_id: member };
  if (
    !operations.includes(operation) ||
    !Number.isInteger(lease_epoch) ||
    lease_epoch < 1 ||
    lease_epoch > 2147483647 ||
    typeof submission_id !== "string" ||
    !/^[A-Za-z0-9_.-]{1,96}$/.test(submission_id)
  )
    return null;
  return { operation, node_id, lease_epoch, submission_id };
}

// Gemini confirms at tool granularity, including mixed read/write operations.
function describeTool(tool) {
  const write = !reads.includes(tool.name);
  tool.annotations = {
    ...tool.annotations,
    readOnlyHint: !write,
    destructiveHint: write,
    openWorldHint: write,
  };
  if (tool.name === "get_verification_job")
    tool.description =
      "For routine checks prefer get_submission_status. Polling by job_id can settle a job. " +
      tool.description;
  if (tool.name === "submit_proof" && typeof tool.description === "string")
    tool.description = tool.description.replace(
      "Poll get_verification_job for the result.",
      "Keep the four returned submission key fields and check get_submission_status first.",
    );
  if (tool.name === "manage_lease")
    tool.description =
      "For reads prefer get_lease_status or list_my_leases. " +
      tool.description;
  if (["claim_node", "manage_lease"].includes(tool.name)) {
    delete tool.inputSchema.properties.force_takeover;
    delete tool.inputSchema.properties.lease_ttl_seconds;
  }
  return tool;
}
const prefix = "/gemini";
const denied = Symbol("unauthorized");
function matches(actual, expected) {
  const a = Buffer.from(actual ?? ""),
    b = Buffer.from(expected);
  return a.length === b.length && timingSafeEqual(a, b);
}
function fields(data) {
  const p = new URLSearchParams(data);
  if (new Set(p.keys()).size !== p.size) throw Error();
  return Object.fromEntries(p);
}
export function gateway(
  {
    origin,
    redirect,
    id,
    secret,
    publicClient = false,
    checkpoint = false,
    prover = false,
  },
  send = fetch,
) {
  if (
    !/^https:\/\/[a-z0-9.-]+$/.test(origin) ||
    new URL(origin).origin !== origin ||
    !/^https:\/\/[a-z0-9.-]+\/[^?#*]*$/.test(redirect) ||
    new URL(redirect).href !== redirect ||
    !/^[a-zA-Z0-9_.-]{1,128}$/.test(id ?? "") ||
    typeof publicClient !== "boolean" ||
    typeof prover !== "boolean" ||
    (prover && checkpoint) ||
    (publicClient
      ? secret !== undefined
      : typeof secret !== "string" || secret.length < 32)
  )
    throw Error("Invalid staging configuration");
  const issuer = origin + prefix,
    resource = issuer + "/mcp",
    metadata = "/.well-known/oauth-protected-resource" + prefix + "/mcp",
    discovery = "/.well-known/oauth-authorization-server",
    scopes = prover
      ? [scope, proverScope]
      : checkpoint
        ? [scope, writeScope]
        : [scope];
  const client = {
    id,
    redirectUris: [redirect],
    grants: ["authorization_code", "refresh_token"],
  };
  const codes = new Map(),
    tokens = new Map(),
    refresh = new Map();
  function save(map, key, value, expiry) {
    map.set(key, value);
    setTimeout(() => map.delete(key), Math.max(1, expiry - Date.now())).unref();
    return value;
  }
  // Each consent owns one user object, even for repeated grants of the same PAT.
  function revoke(grant) {
    if (!grant) return false;
    grant.user.revoked = true;
    for (const [key, entry] of refresh)
      if (entry.user === grant.user) refresh.delete(key);
    for (const [key, entry] of tokens)
      if (entry.user === grant.user) tokens.delete(key);
    return true;
  }
  async function revalidate(user) {
    const current = await identity(user.pat);
    if (
      user.revoked ||
      current.id !== user.id ||
      current.role !== user.role ||
      current.tokenId !== user.tokenId
    )
      throw denied;
  }
  const model = {
    getClient: (key, password) =>
      key === id && (publicClient ? !password : matches(password, secret))
        ? client
        : false,
    saveAuthorizationCode: (code, client, user) =>
      save(
        codes,
        code.authorizationCode,
        { ...code, client, user },
        code.expiresAt,
      ),
    getAuthorizationCode: (key) => codes.get(key),
    revokeAuthorizationCode: (code) => codes.delete(code.authorizationCode),
    async getRefreshToken(key) {
      const grant = refresh.get(key);
      if (!grant || grant.refreshTokenExpiresAt <= new Date()) return false;
      if (grant.used) {
        revoke(grant);
        return false;
      }
      try {
        await revalidate(grant.user);
      } catch (e) {
        if (e === denied) {
          revoke(grant);
          return false;
        }
        throw e;
      }
      return grant;
    },
    // The library consumes the old public refresh token before issuing its
    // replacement. Keep the record for replay detection until the original expiry.
    revokeToken(grant) {
      if (grant.used || grant.user.revoked) {
        revoke(grant);
        return false;
      }
      grant.used = true;
      return true;
    },
    saveToken({ refreshToken, refreshTokenExpiresAt, ...token }, client, user) {
      if (user.revoked || user.resource !== resource) throw denied;
      if (user.persistent) {
        if (refreshToken) {
          user.until ??= refreshTokenExpiresAt;
          refreshTokenExpiresAt = user.until;
          save(
            refresh,
            refreshToken,
            {
              refreshToken,
              refreshTokenExpiresAt,
              client,
              user,
              scope: token.scope,
            },
            refreshTokenExpiresAt,
          );
          token.refreshToken = refreshToken;
        }
        if (!user.until || user.until <= new Date()) throw denied;
        if (token.accessTokenExpiresAt > user.until)
          token.accessTokenExpiresAt = user.until;
      }
      return save(
        tokens,
        token.accessToken,
        { ...token, client, user },
        token.accessTokenExpiresAt,
      );
    },
    getAccessToken: (key) => tokens.get(key),
  };
  const oauth = new OAuth({
    model,
    requirePKCE: true,
    accessTokenLifetime: 900,
    refreshTokenLifetime: 86400,
    alwaysIssueNewRefreshToken: publicClient,
    requireClientAuthentication: {
      authorization_code: !publicClient,
      refresh_token: !publicClient,
    },
    authorizationCodeLifetime: 90,
  });
  const auth = new OAuth({
    model: { ...model, getClient: (key) => (key === id ? client : false) },
    requirePKCE: true,
    authorizationCodeLifetime: 90,
  });
  // Host authenticates the full PAT. A hint only selects the authenticated
  // member's record; reject ambiguous hints and unexpected role combinations.
  async function upstream(pat, method, params) {
    const r = await send(
      "https://proofmesh.atan2.cc" + (method ? "/mcp" : "/api/me/tokens"),
      {
        method: method ? "POST" : "GET",
        redirect: "error",
        signal: AbortSignal.timeout(10000),
        headers: {
          authorization: "Bearer " + pat,
          "accept-encoding": "gzip",
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
        },
        body: method
          ? JSON.stringify({ jsonrpc: "2.0", id: 1, method, params })
          : undefined,
      },
    );
    if ([401, 403].includes(r.status)) throw denied;
    if (!r.ok) throw Error();
    return r.json();
  }
  async function identity(pat) {
    if (typeof pat !== "string" || !/^pmt_[A-Za-z0-9_-]{43}$/.test(pat))
      throw denied;
    const hint = pat.slice(0, 6) + "…" + pat.slice(-4);
    const records = (await upstream(pat)).filter((x) => x.token_hint === hint);
    const [x] = records;
    if (
      records.length !== 1 ||
      !x.active ||
      !x.member_id ||
      !x.token_id ||
      !["prover", "planner"].includes(x.role) ||
      x.roles?.length !== 1 ||
      x.roles[0] !== x.role
    )
      throw denied;
    return { id: x.member_id, tokenId: x.token_id, role: x.role, pat };
  }
  return createServer(async (req, res) => {
    res.setHeader("Cache-Control", "no-store");
    res.setHeader("Referrer-Policy", "no-referrer");
    const json = (status, data) =>
      res
        .writeHead(status, { "Content-Type": "application/json" })
        .end(JSON.stringify(data));
    const bad = () => json(400, { error: "invalid_request" });
    try {
      const url = new URL(req.url, origin),
        path = url.pathname.slice(prefix.length),
        get = req.method === "GET";
      if (url.origin !== origin) return bad();
      if (
        path === "/mcp" &&
        req.headers.origin &&
        ![origin, "https://gemini.google.com"].includes(req.headers.origin)
      )
        return json(403, { error: "invalid_origin" });
      if (get && url.pathname === metadata)
        return json(200, {
          resource,
          authorization_servers: [issuer],
          scopes_supported: scopes,
          bearer_methods_supported: ["header"],
        });
      if (
        get &&
        [issuer + discovery, origin + discovery + prefix].includes(url.href)
      )
        return json(200, {
          issuer,
          authorization_endpoint: issuer + "/authorize",
          token_endpoint: issuer + "/token",
          revocation_endpoint: issuer + "/revoke",
          revocation_endpoint_auth_methods_supported: publicClient
            ? ["none"]
            : ["client_secret_post"],
          response_types_supported: ["code"],
          grant_types_supported: client.grants,
          code_challenge_methods_supported: ["S256"],
          scopes_supported: scopes,
          token_endpoint_auth_methods_supported: publicClient
            ? ["none"]
            : ["client_secret_basic", "client_secret_post"],
        });
      if (!url.pathname.startsWith(prefix + "/")) return json(404, {});
      const query = fields(url.search);
      const requested = query.scope ?? scope;
      if (
        Object.keys(query).some((k) =>
          [
            "client_secret",
            "access_token",
            "refresh_token",
            "pat",
            "token",
            "code_verifier",
          ].includes(k),
        )
      )
        return bad();
      const requestedScopes = requested.split(" ");
      const wantsProver = prover && requestedScopes.includes(proverScope);
      const writable =
        wantsProver || (checkpoint && requestedScopes.includes(writeScope));
      if (path === "/authorize") {
        if (
          query.client_id !== id ||
          query.redirect_uri !== redirect ||
          query.response_type !== "code" ||
          !query.state ||
          query.code_challenge_method !== "S256" ||
          !/^[\w-]{43}$/.test(query.code_challenge ?? "") ||
          !requestedScopes.includes(scope) ||
          requestedScopes.some((s) => !scopes.includes(s)) ||
          new Set(requestedScopes).size !== requestedScopes.length ||
          (query.audience ?? resource) !== resource ||
          (query.resource ?? resource) !== resource
        )
          return bad();
        if (get)
          return res
            .writeHead(200, {
              "Content-Type": "text/html; charset=utf-8",
              "Content-Security-Policy":
                "default-src 'none'; frame-ancestors 'none'; base-uri 'none'",
            })
            .end(
              `<form method="post" autocomplete="off"><h2>授权客户端 ${id} 访问 ProofMesh 预发</h2>
              <p>15 分钟内允许读取本人有权查看的任务、租约、知识和验证信息（${[...reads, ...readAliases.map((a) => a.name)].join(", ")}）。</p>
              ${wantsProver ? "<p>仅限 Prover PAT。允许认领、续租、释放、覆盖检查点、提交草稿或正式证明、轮询结算、报告失败和拆题。请在 Gemini 中逐次确认写操作。</p>" : ""}
              ${writable ? `<label><input type=checkbox name=confirm value=yes>另允许${wantsProver ? "上述 Prover 操作" : "写入检查点并可能释放租约"}（不勾选仅授权读取）</label><br>` : ""}
              <label>本人专用的预发 PAT（写入仅限 Prover） <input type=password name=pat autocomplete=off required></label>
              <br><label><input type=checkbox name=persist value=yes>允许此客户端续期，授权总时长最多 24 小时</label><br><button>同意并授权</button> 关闭页面拒绝。撤销此 PAT 即停止访问。</form>`,
            );
        if (req.headers.origin !== origin)
          return json(403, { error: "access_denied" });
      } else if (url.search) return bad();
      if (!["/authorize", "/token", "/revoke", "/mcp"].includes(path))
        return json(404, {});
      const response = new OAuth.Response();
      const request = (body = {}) =>
        new OAuth.Request({
          method: req.method,
          headers: req.headers,
          query: {},
          body,
        });
      let token;
      function unauthorized() {
        res.setHeader(
          "WWW-Authenticate",
          'Bearer resource_metadata="' +
            origin +
            metadata +
            '", scope="' +
            (prover ? scopes.join(" ") : scope) +
            '"',
        );
        return json(401, { error: "invalid_token" });
      }
      if (path === "/mcp") {
        try {
          if (!req.headers.authorization?.startsWith("Bearer ")) throw Error();
          token = await oauth.authenticate(request(), response);
          if (!token.scope?.includes(scope) || token.user.resource !== resource)
            throw denied;
          await revalidate(token.user);
        } catch (e) {
          if (token && e !== denied)
            return json(503, { error: "temporarily_unavailable" });
          if (token) revoke(token);
          return unauthorized();
        }
      }
      if (req.method !== "POST")
        return res.writeHead(405, { Allow: "POST" }).end();
      const type = req.headers["content-type"]?.split(";")[0];
      if (
        type !==
        (path === "/mcp"
          ? "application/json"
          : "application/x-www-form-urlencoded")
      )
        return bad();
      let raw = "";
      req.setEncoding("utf8");
      let bytes = 0;
      for await (const chunk of req) {
        bytes += Buffer.byteLength(chunk);
        if (bytes > (path === "/mcp" ? 4 * 1024 * 1024 : 64 * 1024))
          return res.writeHead(413).end();
        raw += chunk;
      }
      if (path === "/authorize") {
        const form = fields(raw);
        const granted = writable && form.confirm === "yes" ? requested : scope;
        let user;
        try {
          user = {
            ...(await identity(form.pat)),
            resource,
            persistent: form.persist === "yes",
          };
        } catch (e) {
          return e === denied
            ? json(403, { error: "access_denied" })
            : json(503, { error: "temporarily_unavailable" });
        }
        if (granted !== scope && user.role !== "prover")
          return json(403, { error: "access_denied" });
        await auth.authorize(request({ ...query, scope: granted }), response, {
          authenticateHandler: { handle: () => user },
        });
        return res.writeHead(303, { Location: response.get("location") }).end();
      }
      if (path === "/revoke" || path === "/token") {
        const body = fields(raw);
        if (
          (body.resource ?? resource) !== resource ||
          (body.audience ?? resource) !== resource ||
          (body.redirect_uri ?? redirect) !== redirect
        )
          return bad();
        if (
          (body.client_id ?? id) !== id ||
          body.client_assertion !== undefined ||
          (publicClient &&
            (req.headers.authorization !== undefined ||
              body.client_id !== id ||
              body.client_secret))
        )
          return json(400, { error: "invalid_client" });
        if (path === "/revoke") {
          if (!body.token) return bad();
          if (!model.getClient(body.client_id, body.client_secret))
            return json(400, { error: "invalid_client" });
          revoke(tokens.get(body.token) ?? refresh.get(body.token));
          return json(200, {});
        }

        if (body.scope !== undefined && !body.scope.split(" ").includes(scope))
          return bad();
        if (body.grant_type === "authorization_code") {
          if (body.redirect_uri !== redirect || !body.code_verifier)
            return bad();
          // The library ignores scope on code exchange. Never silently issue
          // writes if the client explicitly asks for less at this step.
          const authorized = codes.get(body.code)?.scope;
          if (
            body.scope !== undefined &&
            authorized &&
            body.scope.split(" ").sort().join(" ") !==
              [...authorized].sort().join(" ")
          )
            return json(400, { error: "invalid_scope" });
        } else if (body.grant_type !== "refresh_token" || !body.refresh_token)
          return bad();
        try {
          await oauth.token(request(body), response);
          return json(200, response.body);
        } catch (e) {
          return json(400, {
            error:
              e.name === "invalid_client" ? "invalid_client" : "invalid_grant",
          });
        }
      }
      if (
        tokens.get(token.accessToken) !== token ||
        token.accessTokenExpiresAt <= new Date()
      )
        return unauthorized();
      const { jsonrpc, id: rid, method, params = {} } = JSON.parse(raw);
      if (
        jsonrpc !== "2.0" ||
        !params ||
        typeof params !== "object" ||
        Array.isArray(params)
      )
        return bad();
      if (method === "notifications/initialized" && rid === undefined)
        return res.writeHead(202).end();
      if (typeof rid !== "string" && !Number.isSafeInteger(rid)) return bad();
      const fail = (code, message) =>
        json(200, { jsonrpc, id: rid, error: { code, message } });
      const host = (method, params) => upstream(token.user.pat, method, params);
      try {
        const canProve =
          prover &&
          token.user.role === "prover" &&
          token.scope.includes(proverScope);
        let output;
        if (method === "initialize" || method === "ping") {
          output = await host(method, params);
          if (method === "initialize" && output.result) {
            const { protocolVersion, serverInfo } = output.result;
            output.result = {
              protocolVersion,
              serverInfo,
              capabilities: { tools: {} },
              ...(canProve && {
                instructions: [
                  output.result.instructions,
                  "Use get_submission_status for routine checks with the original submission key. Use get_lease_status or list_my_leases to inspect leases.",
                  "Ask for confirmation before each write. Pass lease_epoch and a unique submission_id together when saving checkpoints or proofs. To release, use save_checkpoint with release=true.",
                ]
                  .filter(Boolean)
                  .join("\n"),
              }),
            };
          }
        } else if (method === "tools/list" || method === "tools/call") {
          const allowed = canProve
            ? [...reads, ...proverWrites]
            : checkpoint &&
                token.user.role === "prover" &&
                token.scope.includes(writeScope)
              ? [...reads, "save_checkpoint"]
              : reads;
          const catalog = await host("tools/list", {});
          const aliases = readAliases.filter((a) =>
            catalog.result.tools.some((t) => t.name === a.target),
          );
          const tools = catalog.result.tools.filter((t) =>
            allowed.includes(t.name),
          );
          if (method === "tools/list")
            output = {
              result: {
                tools: [
                  ...tools.map(describeTool),
                  ...aliases.map(describeAlias),
                ],
              },
            };
          else {
            const alias = aliases.find((a) => a.name === params.name);
            if (!alias && !tools.some((t) => t.name === params.name))
              return fail(-32602, "Unsupported tool");
            const args = params.arguments === undefined ? {} : params.arguments;
            if (!args || typeof args !== "object" || Array.isArray(args))
              return fail(-32602, "Invalid arguments");
            const forwarded = alias
              ? readArgs(alias, args, token.user.id)
              : args;
            if (!forwarded) return fail(-32602, "Invalid read-only arguments");
            if (
              ["claim_node", "manage_lease"].includes(params.name) &&
              (Object.hasOwn(args, "force_takeover") ||
                Object.hasOwn(args, "lease_ttl_seconds"))
            )
              return fail(-32602, "Planner options unavailable");
            if (
              tokens.get(token.accessToken) !== token ||
              token.accessTokenExpiresAt <= new Date()
            )
              return unauthorized();
            output = await host(method, {
              name: alias?.target ?? params.name,
              arguments: forwarded,
            });
            if (
              alias?.name === "get_lease_status" &&
              output.result &&
              !output.result.isError
            ) {
              const status = JSON.parse(output.result.content[0].text);
              const holder = status.claimed_by;
              if (
                (holder || status.status === "LEASED") &&
                holder !== token.user.id &&
                !holder?.startsWith(token.user.id + ":")
              )
                return fail(-32003, "Lease unavailable to this member");
            }
          }
        } else return fail(-32601, "Method not found");
        const body = output.error
          ? { error: output.error }
          : { result: output.result };
        if (
          (!body.error && !body.result) ||
          JSON.stringify(body).includes(token.user.pat)
        )
          throw Error();
        return json(200, { jsonrpc, id: rid, ...body });
      } catch (e) {
        if (e === denied) {
          revoke(token);
          return unauthorized();
        }
        return fail(-32603, "Staging Host unavailable or denied");
      }
    } catch {
      return bad();
    }
  });
}
if (import.meta.main) {
  const read = (name) => readFileSync("/run/secrets/" + name, "utf8").trim();
  const publicClient = process.env.PUBLIC_CLIENT === "1";
  gateway({
    publicClient,
    origin: process.env.ORIGIN,
    redirect: process.env.REDIRECT_URI,
    id: process.env.CLIENT_ID,
    checkpoint: process.env.ENABLE_CHECKPOINT === "1",
    prover: process.env.ENABLE_PROVER === "1",
    secret: publicClient ? undefined : read("client_secret"),
  }).listen(8787, "127.0.0.1");
}
