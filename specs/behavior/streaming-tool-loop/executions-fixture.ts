import { randomUUID } from "node:crypto";
import { createServer, request, type Server } from "node:http";
import { once } from "node:events";
import type { Protocol } from "./harness";

const VERSION = "control/1.0.0-beta.3";

export async function provision(
  control: string,
  admin: string,
  protocol: Protocol,
  model: string,
  url: string,
  secret: string,
  remoteDeployment?: string,
  filePermissions: string[] = [],
) {
  const base = control + "/v1beta/control";
  const headers = new Headers({
    authorization: "Bearer " + admin,
    "content-type": "application/json",
  });
  const discovery = await fetch(base + "/capabilities", { headers });
  if (!discovery.ok)
    throw new Error("Control discovery failed: " + discovery.status);
  const { installation_id } = (await discovery.json()).tenancy;
  headers.set("Bitrouter-Installation-Id", installation_id);
  const tenant = "/tenants/behavior";
  const scope = { kind: "tenant" };
  const expires_at = new Date(Date.now() + 3_600_000).toISOString();
  const command = (fields: object) => ({
    operation_id: randomUUID(),
    installation_id,
    ...fields,
  });
  async function send(path: string, method = "GET", body?: object) {
    const response = await fetch(base + path, {
      method,
      headers,
      body: body && JSON.stringify(body),
    });
    if (!response.ok)
      throw new Error(
        method +
          " " +
          path +
          " failed: " +
          response.status +
          " " +
          (await response.text()),
      );
    return (await response.json()).result;
  }
  const write = (path: string, method: string, input: object) =>
    send(path, method, { spec_version: VERSION, input });
  await write(
    tenant,
    "PUT",
    command({ expected_revision: null, state: "active" }),
  );
  await write(
    "/principals/behavior",
    "PUT",
    command({ expected_revision: null, issuer: "behavior", subject: "client" }),
  );
  const binding = await write(
    tenant + "/bindings/client",
    "PUT",
    command({
      expected_revision: null,
      principal_id: "behavior",
      role: "editor",
      scope,
      expires_at,
      expected_management_owner: null,
    }),
  );
  const access = await write(tenant + "/access-credentials", "POST", {
    kind: "bound",
    credential: command({
      expected_authority_revision: binding.authority_revision,
      principal_id: "behavior",
      permissions: ["execution.submit", "credential.use", "receipt.read", ...filePermissions],
      scope,
      expires_at,
      rotate_credential_id: null,
      binding_id: "client",
    }),
  });
  const slot = await send(tenant + "/upstream-credentials/key", "PUT", {
    spec_version: VERSION,
    ...command({ expected_revision: null, secret }),
  });
  const ref = (kind: string, id: string, revision: string) => ({
    owner_kind: "tenant",
    owner_id: "behavior",
    resource_kind: kind,
    resource_id: id,
    revision_id: revision,
  });
  const route = await write(
    tenant + "/routes/" + model,
    "PUT",
    command({
      expected_revision: null,
      definition: {
        kind: "route",
        selector: model,
        policy: null,
        routing: {
          providers: {
            source: {
              api_base: remoteDeployment
                ? { executions: url, deployment: remoteDeployment }
                : url,
              api_protocol: [{ "*": protocol }],
              models: [{ id: model, capabilities: ["file_input", "image_input", "tools"] }],
            },
          },
          models: {
            [model]: {
              strategy: "priority",
              endpoints: [{ provider: "source", service_id: model }],
            },
          },
        },
        credentials: [
          {
            provider: "source",
            account: "default",
            credential: ref("credential", "key", slot.resource_revision),
          },
        ],
      },
    }),
  );
  const deployment = await write(tenant + "/deployments/" + model, "PUT", {
    configuration: command({
      expected_authority_revision: route.authority_revision,
      document: {
        routes: [ref("route", model, route.resource_revision)],
        policy: null,
        eval_publication: false,
        generation_defaults: { max_output_tokens: 4096, temperature: 1 },
        limits: { active_executions: 8, queued_work: 0 },
      },
    }),
    protocol,
  });
  const active = await send(tenant + "/active-configuration");
  await write(
    tenant + "/active-configuration",
    "PUT",
    command({
      expected_authority_revision: active.authority_revision,
      expected_active_revision: null,
      revision_id: deployment.revision_id,
    }),
  );
  return {
    token: access.secret as string,
    deployment: deployment.deployment_refs[0] as string,
    async issue(principal: string, permissions: string[]) {
      if (principal !== "behavior") await write("/principals/" + principal, "PUT", command({ expected_revision: null, issuer: "behavior", subject: principal }));
      const grant = await write(tenant + "/bindings/" + principal, "PUT", command({expected_revision: null, principal_id: principal, role: "editor", scope, expires_at, expected_management_owner: null}));
      const issued = await write(tenant + "/access-credentials", "POST", {kind:"bound", credential:command({expected_authority_revision:grant.authority_revision,principal_id:principal,permissions,scope,expires_at,rotate_credential_id:null,binding_id:principal})});
      return issued.secret as string;
    },
  };
}

export interface Exchange {
  sequence: number;
  messagesHeaders: Record<string, string>;
  id: string;
  method: string;
  status: number;
  executionId?: string;
  contentType?: string;
  location?: string;
  body: string;
  events: string;
}

// Observe both HTTP boundaries without parsing or rewriting the request or response body.
export async function observeHttp(port: number) {
  const exchanges: Exchange[] = [];
  let nextSequence = 0;
  const server = createServer((incoming, outgoing) => {
    const sequence = nextSequence++;
    const messagesHeaders: Record<string, string> = {};
    for (const name of ["anthropic-version", "anthropic-beta"]) {
      const value = incoming.headers[name];
      if (value)
        messagesHeaders[name] = Array.isArray(value) ? value.join(",") : value;
    }
    const path = incoming.url ?? "";
    if (
      !/^\/(?:v1\/messages(?:\?beta=true)?|v1\/responses|v1beta\/executions\/[A-Za-z0-9_-]+)$/.test(
        path,
      )
    ) {
      outgoing.writeHead(404).end();
      return;
    }
    const body: Buffer[] = [];
    const events: Buffer[] = [];
    const forward = request(
      {
        hostname: "127.0.0.1",
        port,
        path,
        method: incoming.method,
        headers: { ...incoming.headers, host: "127.0.0.1:" + port },
        agent: false,
      },
      (response) => {
        outgoing.writeHead(response.statusCode!, response.headers);
        response.on("data", (chunk: Buffer) => events.push(chunk));
        response.on("end", () =>
          exchanges.push({
            sequence,
            messagesHeaders,
            method: incoming.method!,
            id: path.split("?", 1)[0],
            status: response.statusCode!,
            location: response.headers.location,
            executionId: response.headers["bitrouter-execution-id"]?.toString(),
            contentType: response.headers["content-type"],
            body: Buffer.concat(body).toString(),
            events: Buffer.concat(events).toString(),
          }),
        );
        response.on("error", () => outgoing.destroy());
        response.pipe(outgoing);
      },
    );
    forward.on("error", () => outgoing.destroy());
    incoming.on("data", (chunk: Buffer) => body.push(chunk));
    incoming.pipe(forward);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (!address || typeof address === "string")
    throw new Error("missing observation port");
  return { server, exchanges, url: "http://127.0.0.1:" + address.port };
}

export async function closeObserver(server: Server) {
  const closed = once(server, "close");
  server.close();
  server.closeAllConnections();
  await closed;
}
