import OpenAI from "openai";
import Anthropic from "@anthropic-ai/sdk";
import { expect, test } from "vitest";
import { NativeHttpRun } from "../streaming-tool-loop/harness";

test("official SDKs share one persisted file resource across Files dialects", async () => {
  const run = await NativeHttpRun.start("responses", [], (uri) => ({
    files: { enabled: true },
    providers: { behavior: { api_base: uri, api_key: "fixture", api_protocol: [{ "*": "responses" }], models: [{ id: "test-model" }] } },
  }));
  try {
    const openai = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const anthropic = new Anthropic({ baseURL: run.endpoint, apiKey: "local", maxRetries: 0 });
    const original = "A reusable original. 中文\n";
    const first = await openai.files.create({ file: new File([original], "first.txt", { type: "text/plain" }), purpose: "user_data" }, { headers: { "Idempotency-Key": "upload-once" } });
    const replay = await openai.files.create({ file: new File([original], "first.txt", { type: "text/plain" }), purpose: "user_data" }, { headers: { "Idempotency-Key": "upload-once" } });
    expect(replay.id).toBe(first.id);
    expect(await (await openai.files.content(first.id)).text()).toBe(original);
    const fromMessages = await anthropic.files.retrieveMetadata(first.id);
    expect(fromMessages).toMatchObject({ id: first.id, type: "file", downloadable: true });
    const second = await anthropic.files.upload({ file: new File(["second original"], "second.txt", { type: "text/plain" }) });
    const ids: string[] = [];
    for await (const file of anthropic.files.list({ limit: 1 })) ids.push(file.id);
    expect(ids.sort()).toEqual([first.id, second.id].sort());
    await anthropic.files.delete(first.id);
    await expect(openai.files.retrieve(first.id)).rejects.toMatchObject({ status: 404 });
    await expect(openai.files.create({ file: new File([original], "first.txt", { type: "text/plain" }), purpose: "user_data" }, { headers: { "Idempotency-Key": "upload-once" } })).rejects.toMatchObject({ status: 410 });
    expect(run.requests()).toHaveLength(0);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

import { chatReply, messagesReply, responsesReply, responseText, sse, parseSse } from "../streaming-tool-loop/deepseek-http-fixtures";

const IMAGE = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAX+XDSwAAAABJRU5ErkJggg==";
const PDF = "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [] /Count 0 >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n";
const formats = ["responses", "chat_completions", "messages"] as const;
function routing(uri: string) {
  return { files: { enabled: true }, providers: Object.fromEntries(formats.map((protocol) => [protocol, {
    api_base: uri, api_key: "fixture", api_protocol: [{ "*": protocol }],
    models: ["one", "two"].map((id) => ({ id: `${protocol}/${id}`, capabilities: ["file_input", "image_input"] })),
  }])) };
}
function reply(protocol: typeof formats[number], turn: number, model = "test-model") {
  if (protocol === "messages") return { path: "/messages", json: { ...messagesReply(turn, [{ type: "text", text: "ack" }]), model } };
  if (protocol === "chat_completions") return { path: "/chat/completions", json: { ...chatReply(turn, { role: "assistant", content: "ack" }), model } };
  return { path: "/responses", json: { ...responsesReply(turn, [responseText("ack")]), model } };
}

test("one upload feeds multiple models and providers through all three public SDK APIs", async () => {
  const run = await NativeHttpRun.start("responses", [...[...formats, ...formats].map((p,i) => reply(p,i,i<3 ? "one" : "two")), reply("responses",6,"two")], routing);
  try {
    const openai = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const anthropic = new Anthropic({ baseURL: run.endpoint, apiKey: "local", maxRetries: 0 });
    const pdf = await openai.files.create({ file: new File([PDF], "report.pdf", { type: "application/pdf" }), purpose: "user_data" });
    const image = await openai.files.create({ file: new File([Buffer.from(IMAGE, "base64")], "image.png", { type: "image/png" }), purpose: "user_data" });
    for (const kind of ["pdf", "image"] as const) {
      const id = kind === "pdf" ? pdf.id : image.id;
      await openai.responses.create({ model: `responses/${kind === "pdf" ? "one" : "two"}`, input: [{ role: "user", content: [
        kind === "pdf" ? { type: "input_file", file_id: id } : { type: "input_image", file_id: id },
      ] }] });
      await openai.chat.completions.create({ model: `chat_completions/${kind === "pdf" ? "one" : "two"}`, messages: [{ role: "user", content: [
        kind === "pdf" ? { type: "file", file: { file_id: id } } : { type: "image_url", image_url: { url: `bitrouter-file://${id}` } },
      ] }] });
      await anthropic.messages.create({ model: `messages/${kind === "pdf" ? "one" : "two"}`, max_tokens: 32, messages: [{ role: "user", content: [
        kind === "pdf" ? { type: "document", source: { type: "file", file_id: id } } : { type: "image", source: { type: "file", file_id: id } },
      ] }] });
    }
    await openai.responses.create({model:"responses/two",input:[
      {role:"user",content:[{type:"input_file",file_id:pdf.id}]},
      {role:"assistant",content:"ack"},
      {role:"user",content:[{type:"input_text",text:"Review it again"},{type:"input_file",file_id:pdf.id}]},
    ]});
    const requests = await run.waitForRequests(7);
    expect(requests).toHaveLength(7);
    const serialized = JSON.stringify(requests);
    expect(serialized).not.toContain("file_br_");
    expect(serialized).not.toContain("bitrouter-file:");
    const encoded = Buffer.from(PDF).toString("base64");
    for (const request of requests.slice(0, 3)) expect(JSON.stringify(request.body)).toContain(encoded);
    for (const request of requests.slice(3,6)) expect(JSON.stringify(request.body)).toContain(IMAGE);
    expect(requests.map((r) => r.path)).toEqual([...formats, ...formats, "responses" as const].map((p) => reply(p, 1).path));
    expect(requests[0].body.model).toBe("responses/one");
    expect(requests[6].body.model).toBe("responses/two");
    expect(JSON.stringify(requests[6].body)).toContain(encoded);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("native document attributes and custom chunk indices survive managed image resolution", async () => {
  const run = await NativeHttpRun.start("messages", [reply("messages", 1,"one"), reply("messages", 2,"two")], routing);
  try {
    const openai = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const anthropic = new Anthropic({ baseURL: run.endpoint, apiKey: "local", maxRetries: 0 });
    const text = await openai.files.create({ file: new File(["原文\nsecond line"], "report.txt", { type: "text/plain" }), purpose: "user_data" });
    const image = await openai.files.create({ file: new File([Buffer.from(IMAGE, "base64")], "image.png", { type: "image/png" }), purpose: "user_data" });
    await anthropic.messages.create({ model: "messages/one", max_tokens: 32, messages: [{ role: "user", content: [{
      type: "document", source: { type: "file", file_id: text.id }, title: "Explicit title", context: "Task context", citations: { enabled: true },
    }] }] });
    await anthropic.messages.create({ model: "messages/two", max_tokens: 32, messages: [{ role: "user", content: [{
      type: "document", title: "Chunks", context: "Retain each boundary", citations: { enabled: true }, source: { type: "content", content: [
        { type: "text", text: "First chunk" }, { type: "image", source: { type: "file", file_id: image.id } }, { type: "text", text: "Second chunk" },
      ] },
    }] }] });
    const requests = await run.waitForRequests(2);
    expect(requests[0].body.messages[0].content[0]).toMatchObject({ title: "Explicit title", context: "Task context", citations: { enabled: true }, source: { type: "text", media_type: "text/plain", data: "原文\nsecond line" } });
    expect(requests[1].body.messages[0].content[0].source.content).toEqual([
      { type: "text", text: "First chunk" }, { type: "image", source: { type: "base64", media_type: "image/png", data: IMAGE } }, { type: "text", text: "Second chunk" },
    ]);
    const invalid = await fetch(`${run.endpoint}/v1/responses`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: "responses/one", input: [{ role: "user", content: [{ type: "input_image", file_id: text.id }] }] }) });
    expect(invalid.status).toBe(400);
    expect(run.requests()).toHaveLength(2);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("UTF-8 files retain document semantics and incompatible targets receive no request", async () => {
  const run = await NativeHttpRun.start("responses", [reply("responses", 1), reply("messages", 2)], routing);
  try {
    const openai = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const anthropic = new Anthropic({ baseURL: run.endpoint, apiKey: "local", maxRetries: 0 });
    const original = "中文 source\nsecond line\r\n";
    const text = await openai.files.create({ file: new File([original], "source.txt", { type: "text/plain" }), purpose: "user_data" });
    await openai.responses.create({ model: "responses/one", input: [{ role: "user", content: [{ type: "input_file", file_id: text.id }] }] });
    await anthropic.messages.create({ model: "messages/two", max_tokens: 32, messages: [{ role: "user", content: [{ type: "document", source: { type: "file", file_id: text.id } }] }] });
    await expect(openai.chat.completions.create({ model: "chat_completions/one", messages: [{ role: "user", content: [{ type: "file", file: { file_id: text.id } }] }] })).rejects.toMatchObject({ status: 400 });
    const requests = await run.waitForRequests(2);
    expect(requests[0].body.input[0].content[0]).toMatchObject({ type: "input_file", file_data: `data:text/plain;base64,${Buffer.from(original).toString("base64")}` });
    expect(requests[1].body.messages[0].content[0]).toMatchObject({ type: "document", source: { type: "text", media_type: "text/plain", data: original } });
    expect(run.requests()).toHaveLength(2);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("interfaces requiring provider upload are excluded by declaration", async () => {
  const run = await NativeHttpRun.start("responses", [], (uri) => {
    const config = routing(uri);
    config.providers.responses.models = config.providers.responses.models.map((model) => ({ ...model, compatibility: { responses: { document_inputs: "uploaded_only" } } }));
    return config;
  });
  try {
    const openai = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const file = await openai.files.create({ file: new File([PDF], "report.pdf", { type: "application/pdf" }), purpose: "user_data" });
    await expect(openai.responses.create({ model: "responses/one", input: [{ role: "user", content: [{ type: "input_file", file_id: file.id }] }] })).rejects.toMatchObject({ status: 400 });
    expect(run.requests()).toHaveLength(0);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("base64 expansion respects the remote Executions 16 MiB limit before any send", async () => {
  const run = await NativeHttpRun.start("responses", [], (uri) => ({
    files: { enabled: true }, providers: { remote: {
      api_base: { executions: uri }, api_key: "fixture", api_protocol: [{ "*": "responses" }],
      models: [{ id: "remote/model", capabilities: ["file_input"] }],
    } },
  }));
  try {
    const openai = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const bytes = Buffer.alloc(13 * 1024 * 1024, 32); bytes.write(PDF);
    const file = await openai.files.create({ file: new File([bytes], "large.pdf", { type: "application/pdf" }), purpose: "user_data" });
    await expect(openai.responses.create({ model: "remote/model", input: [{ role: "user", content: [{ type: "input_file", file_id: file.id }] }] })).rejects.toMatchObject({ status: 413 });
    expect(run.requests()).toHaveLength(0);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

import { closeObserver, observeHttp } from "../streaming-tool-loop/executions-fixture";

const tenantRouting = () => ({files:{enabled:true},providers:{}});
function execution(run: NativeHttpRun, file: string) {
  return {spec_version:"executions/1.0.0-beta.5",routing:{targets:[run.tenant!.deployment]},input:{protocol:"responses",body:{model:"test-model",input:[{role:"user",content:[{type:"input_file",file_id:file}]}]}}};
}
function putExecution(run: NativeHttpRun, id: string, body: object) {
  return fetch(`${run.endpoint}/v1beta/executions/${id}`,{method:"PUT",redirect:"manual",headers:{authorization:`Bearer ${run.key}`,"content-type":"application/json",accept:"text/event-stream"},body:JSON.stringify(body)});
}

test("persisted files survive restart and tenant Executions replay survives file deletion and restart", async () => {
  const run = await NativeHttpRun.start("responses",[reply("responses",1)],tenantRouting,{});
  try {
    const client = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:run.key,maxRetries:0});
    const file = await client.files.create({file:new File([PDF],"original.pdf",{type:"application/pdf"}),purpose:"user_data"});
    await run.restart();
    expect(await (await client.files.content(file.id)).text()).toBe(PDF);
    const body = execution(run,file.id);
    const first = await putExecution(run,"original",body);
    const events = await first.text();
    expect(first.status,events).toBe(201);
    expect(events).toContain('"state":"succeeded"');
    expect(events).toContain('"spec_version":"executions/1.0.0-beta.5"');
    await client.files.delete(file.id);
    const duplicate = await putExecution(run,"original",body);
    expect(duplicate.status,await duplicate.text()).toBe(303);
    const fresh = await putExecution(run,"new",body);
    expect(fresh.status,await fresh.text()).toBe(404);
    const changed = await putExecution(run,"original",execution(run,"file_br_00000000000000000000000000000000"));
    expect(changed.status,await changed.text()).toBe(409);
    await run.restart();
    expect((await putExecution(run,"original",body)).status).toBe(303);
    const status = await fetch(`${run.endpoint}/v1beta/executions/original`,{headers:{authorization:`Bearer ${run.key}`}});
    expect(status.status).toBe(200);
    expect(await status.json()).toMatchObject({spec_version:"executions/1.0.0-beta.5",receipt:{state:"succeeded"}});
    expect(await run.waitForRequests(1)).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally {await run.dispose();}
});

test("tenant file permissions and principal isolation apply to resources and inference", async () => {
  const run = await NativeHttpRun.start("responses",[reply("responses",1)],tenantRouting,{});
  try {
    const client = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:run.key,maxRetries:0});
    const file = await client.files.create({file:new File([PDF],"private.pdf",{type:"application/pdf"}),purpose:"user_data"});
    const anthropic = new Anthropic({baseURL:run.endpoint,apiKey:run.key,maxRetries:0});
    expect((await anthropic.files.retrieveMetadata(file.id)).id).toBe(file.id);
    const sibling = await run.tenant!.issue("sibling",["files.read","files.write","execution.submit","credential.use","receipt.read"]);
    const foreign = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:sibling,maxRetries:0});
    await expect(foreign.files.retrieve(file.id)).rejects.toMatchObject({status:404});
    await expect(foreign.files.delete(file.id)).rejects.toMatchObject({status:404});
    await expect(foreign.responses.create({model:"test-model",input:[{role:"user",content:[{type:"input_file",file_id:file.id}]}]})).rejects.toMatchObject({status:404});
    const ungranted = await run.tenant!.issue("ungranted",["execution.submit","credential.use","receipt.read"]);
    const denied = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:ungranted,maxRetries:0});
    await expect(denied.files.list()).rejects.toMatchObject({status:403});
    await expect(denied.files.create({file:new File([PDF],"x.pdf",{type:"application/pdf"}),purpose:"user_data"})).rejects.toMatchObject({status:403});
    const writer = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:await run.tenant!.issue("writer",["files.write"]),maxRetries:0});
    const written = await writer.files.create({file:new File([PDF],"write-only.pdf",{type:"application/pdf"}),purpose:"user_data"});
    await expect(writer.files.retrieve(written.id)).rejects.toMatchObject({status:403});
    await writer.files.delete(written.id);
    const raw = await putExecution(run,"raw",execution(run,"file-provider-issued"));
    expect(raw.status,await raw.text()).toBe(422);
    const retired = await putExecution(run,"old",{...execution(run,file.id),spec_version:"executions/1.0.0-beta.4"});
    expect(retired.status,await retired.text()).toBe(400);
    await client.responses.create({model:"test-model",input:[{role:"user",content:[{type:"input_file",file_id:file.id}]}]});
    const requests = await run.waitForRequests(1);
    expect(JSON.stringify(requests)).toContain(Buffer.from(PDF).toString("base64"));
    expect(JSON.stringify(requests)).not.toContain(file.id);
    expect(run.requests()).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally {await run.dispose();}
});

test("two real Cores carry self-contained input without creating an inner file resource", async () => {
  const inner = await NativeHttpRun.start("responses",[reply("responses",1)],tenantRouting,{});
  const observer = await observeHttp(Number(new URL(inner.endpoint).port));
  let outer: NativeHttpRun | undefined;
  try {
    outer = await NativeHttpRun.start("responses",[],() => ({files:{enabled:true},providers:{remote:{api_base:{executions:observer.url,deployment:inner.tenant!.deployment},api_key:inner.key,api_protocol:[{"*":"responses"}],models:[{id:"test-model",capabilities:["file_input","image_input"]}]}}}));
    const client = new OpenAI({baseURL:`${outer.endpoint}/v1`,apiKey:outer.key,maxRetries:0});
    const file = await client.files.create({file:new File([PDF],"report.pdf",{type:"application/pdf"}),purpose:"user_data"});
    await client.responses.create({model:"test-model",input:[{role:"user",content:[{type:"input_file",file_id:file.id}]}]});
    const received = await inner.waitForRequests(1);
    expect(JSON.stringify(received)).toContain(Buffer.from(PDF).toString("base64"));
    expect(JSON.stringify(received)).not.toContain(file.id);
    await expect.poll(() => observer.exchanges.length).toBe(1);
    expect(observer.exchanges[0]).toMatchObject({method:"PUT",status:201});
    expect(observer.exchanges[0].body).not.toContain("file_br_");
    expect(JSON.parse(observer.exchanges[0].body).spec_version).toBe("executions/1.0.0-beta.5");
    const innerClient = new OpenAI({baseURL:`${inner.endpoint}/v1`,apiKey:inner.key,maxRetries:0});
    expect((await innerClient.files.list()).data).toEqual([]);
    expect(outer.requests()).toEqual([]);
    expect(inner.errors()).toEqual([]);
  } finally {await outer?.dispose();await closeObserver(observer.server);await inner.dispose();}
});

const OTHER_IMAGES = [
  {
    "mime": "image/jpeg",
    "data": "/9j/4AAQSkZJRgABAgAAAQABAAD/wAARCAABAAEDAREAAhEBAxEB/9sAQwAIBgYHBgUIBwcHCQkICgwUDQwLCwwZEhMPFB0aHx4dGhwcICQuJyAiLCMcHCg3KSwwMTQ0NB8nOT04MjwuMzQy/9sAQwEJCQkMCwwYDQ0YMiEcITIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIy/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9oADAMBAAIRAxEAPwD5/oA//9k="
  },
  {
    "mime": "image/webp",
    "data": "UklGRhoAAABXRUJQVlA4TA0AAAAvAAAAAM1VICICEREJAA=="
  },
  {
    "mime": "image/gif",
    "data": "R0lGODlhAQABAIAAAAAAAAAAACH5BAgAAAAALAAAAAABAAEAgAAAAAAAAAICRAEAOw=="
  }
];

test("PDF and all four static image formats survive every directed protocol pair", async () => {
  const media = [{mime:"application/pdf",data:Buffer.from(PDF).toString("base64")}, {mime:"image/png",data:IMAGE}, ...OTHER_IMAGES];
  const steps = media.flatMap(() => formats.flatMap(() => formats.map((p,i) => reply(p,i))));
  const run = await NativeHttpRun.start("responses",steps,routing);
  try {
    const client = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:run.key,maxRetries:0});
    let count = 0;
    for (const original of media) {
      const image = original.mime.startsWith("image/");
      const file = await client.files.create({file:new File([Buffer.from(original.data,"base64")],image?"image":"document.pdf",{type:original.mime}),purpose:"user_data"});
      for (const input of formats) for (const target of formats) {
        const model = `${target}/one`;
        const part = input === "responses"
          ? {type:image?"input_image":"input_file",file_id:file.id}
          : input === "messages"
          ? {type:image?"image":"document",source:{type:"file",file_id:file.id}}
          : image ? {type:"image_url",image_url:{url:`bitrouter-file://${file.id}`}}
          : {type:"file",file:{file_id:file.id}};
        const messages = [{role:"user",content:[part]}];
        const body = input === "responses" ? {model,input:messages} : {model,messages,...(input==="messages"?{max_tokens:32}:{})};
        const response = await fetch(`${run.endpoint}/v1/${input === "chat_completions"?"chat/completions":input}`,{method:"POST",headers:{"content-type":"application/json","anthropic-version":"2023-06-01"},body:JSON.stringify(body)});
        expect(response.status,`${original.mime} ${input} -> ${target}: ${await response.text()}`).toBe(200);
        const requests = await run.waitForRequests(++count);
        expect(JSON.stringify(requests.at(-1)!.body)).toContain(original.data);
        expect(JSON.stringify(requests.at(-1)!.body)).not.toContain(file.id);
      }
    }
    expect(run.requests()).toHaveLength(45);
    expect(run.errors()).toEqual([]);
  } finally {await run.dispose();}
});

test("native PDF detail is retained and unsupported cross-protocol document attributes never dispatch", async () => {
  const run = await NativeHttpRun.start("responses",[reply("responses",1)],routing);
  try {
    const client = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:run.key,maxRetries:0});
    const anthropic = new Anthropic({baseURL:run.endpoint,apiKey:run.key,maxRetries:0});
    const file = await client.files.create({file:new File([PDF],"detail.pdf",{type:"application/pdf"}),purpose:"user_data"});
    const post = (model: string) => fetch(`${run.endpoint}/v1/responses`,{method:"POST",headers:{"content-type":"application/json"},body:JSON.stringify({model,input:[{role:"user",content:[{type:"input_file",file_id:file.id,detail:"high"}]}]})});
    const native = await post("responses/one");
    expect(native.status,await native.text()).toBe(200);
    expect((await run.waitForRequests(1))[0].body.input[0].content[0].detail).toBe("high");
    for (const target of ["chat_completions","messages"]) {
      const refused = await post(`${target}/one`);
      expect(refused.status,await refused.text()).toBe(400);
    }
    for (const target of ["chat_completions","responses"]) {
      await expect(anthropic.messages.create({model:`${target}/one`,max_tokens:32,messages:[{role:"user",content:[{type:"document",source:{type:"file",file_id:file.id},context:"Preserve",citations:{enabled:true}}]}]})).rejects.toMatchObject({status:400});
    }
    expect(run.requests()).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally {await run.dispose();}
});

for (const cancel of [false,true]) test(`admitted file snapshot survives deletion${cancel?" and cancellation reserves the original execution":" while provider work completes"}`,async () => {
  const run = await NativeHttpRun.start("responses",[{...reply("responses",1),delay_ms:1000}],tenantRouting,{});
  try {
    const client = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:run.key,maxRetries:0});
    const file = await client.files.create({file:new File([PDF],"active.pdf",{type:"application/pdf"}),purpose:"user_data"});
    const body = execution(run,file.id);
    const pending = putExecution(run,"active",body);
    await run.waitForRequests(1);
    await client.files.delete(file.id);
    if (cancel) {
      const stop = await fetch(`${run.endpoint}/v1beta/executions/active/cancel`,{method:"PUT",headers:{authorization:`Bearer ${run.key}`,"content-type":"application/json"},body:JSON.stringify({spec_version:"executions/1.0.0-beta.5"})});
      expect(stop.status,await stop.text()).toBe(200);
    }
    const response = await pending;
    const events = await response.text();
    expect(response.status,events).toBe(201);
    if (!cancel) expect(events).toContain('"state":"succeeded"');
    await expect.poll(async () => {
      const status = await fetch(`${run.endpoint}/v1beta/executions/active`,{headers:{authorization:`Bearer ${run.key}`}});
      return (await status.json()).receipt?.state;
    }).toBe(cancel?"cancelled":"succeeded");
    expect((await putExecution(run,"active",body)).status).toBe(303);
    expect(run.requests()).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally {await run.dispose();}
});

test("tenant Messages accepts its existing x-api-key authentication with managed files",async () => {
  const run = await NativeHttpRun.start("messages",[reply("messages",1)],tenantRouting,{});
  try {
    const client = new OpenAI({baseURL:`${run.endpoint}/v1`,apiKey:run.key,maxRetries:0});
    const file = await client.files.create({file:new File([PDF],"messages.pdf",{type:"application/pdf"}),purpose:"user_data"});
    const headers = {"x-api-key":run.key,"anthropic-version":"2023-06-01","content-type":"application/json"};
    const metadata = await fetch(`${run.endpoint}/v1/files/${file.id}`,{headers});
    expect(metadata.status,await metadata.text()).toBe(200);
    const ambiguous = await fetch(`${run.endpoint}/v1/files/${file.id}`,{headers:{...headers,authorization:`Bearer ${run.key}`}});
    expect(ambiguous.status,await ambiguous.text()).toBe(400);
    const response = await fetch(`${run.endpoint}/v1/messages`,{method:"POST",headers,body:JSON.stringify({model:"test-model",max_tokens:32,messages:[{role:"user",content:[{type:"document",source:{type:"file",file_id:file.id}}]}]})});
    expect(response.status,await response.text()).toBe(200);
    expect(JSON.stringify(await run.waitForRequests(1))).toContain(Buffer.from(PDF).toString("base64"));
    expect(run.errors()).toEqual([]);
  } finally {await run.dispose();}
});

const CITATIONS = [
  { type: "page_location", cited_text: "page", document_index: 2, document_title: "PDF", start_page_number: 1, end_page_number: 3, file_id: null },
  { type: "char_location", cited_text: "text", document_index: 0, document_title: null, start_char_index: 3, end_char_index: 7 },
  { type: "content_block_location", cited_text: "chunk", document_index: 1, document_title: "Chunks", start_block_index: 1, end_block_index: 2, file_id: null },
];

function citedReply() {
  return messagesReply(1, CITATIONS.map((citation, i) => ({ type: "text", text: `answer ${i}`, citations: [citation] })));
}
function citedStream() {
  return [sse("message_start", { type: "message_start", message: { ...messagesReply(1, []), stop_reason: null } }),
    ...CITATIONS.flatMap((citation, index) => [
      sse("content_block_start", { type: "content_block_start", index, content_block: { type: "text", text: "" } }),
      sse("content_block_delta", { type: "content_block_delta", index, delta: { type: "text_delta", text: `answer ${index}` } }),
      sse("content_block_delta", { type: "content_block_delta", index, delta: { type: "citations_delta", citation } }),
      sse("content_block_stop", { type: "content_block_stop", index }),
    ]), sse("message_delta", { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 7 } }),
    sse("message_stop", { type: "message_stop" }),
  ].join("");
}

test("native document citation locations survive JSON, SDK history replay and SSE", async () => {
  const run = await NativeHttpRun.start("messages", [{ path: "/messages", json: citedReply() }, reply("messages", 2), { path: "/messages", sse: citedStream() }], routing);
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: "local", maxRetries: 0 });
    const result = await client.messages.create({ model: "messages/one", max_tokens: 32, messages: [{ role: "user", content: "Cite the source" }] });
    expect(result.content).toEqual(citedReply().content);
    await client.messages.create({ model: "messages/one", max_tokens: 32, messages: [{ role: "user", content: "Cite the source" }, { role: "assistant", content: result.content.map((block: any) => ({ ...block, citations: block.citations.map((citation: any) => ({ ...citation, file_id: "file_br_history_must_not_be_forwarded" })) })) }, { role: "user", content: "Continue" }] });
    const stream = await client.messages.create({ model: "messages/one", max_tokens: 32, stream: true, messages: [{ role: "user", content: "Cite the source" }] });
    const deltas: unknown[] = [];
    for await (const event of stream) if (event.type === "content_block_delta" && event.delta.type === "citations_delta") deltas.push({ index: event.index, citation: event.delta.citation });
    expect(deltas).toEqual(CITATIONS.map((citation, index) => ({ index, citation })));
    expect(run.requests()[1].body.messages[1].content).toEqual(result.content.map((block: any) => ({ ...block, citations: block.citations.map(({file_id, ...citation}: any) => citation) })));
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("native citation output is refused on both foreign JSON and streaming wires", async () => {
  const steps = [0,1].flatMap(() => [{ path: "/messages", json: citedReply() }, { path: "/messages", sse: citedStream() }]);
  const run = await NativeHttpRun.start("responses", steps, routing);
  try {
    for (const [path, request] of [
      ["responses", { model: "messages/one", input: "Cite the source" }],
      ["chat/completions", { model: "messages/one", messages: [{ role: "user", content: "Cite the source" }] }],
    ] as const) {
      const json = await fetch(`${run.endpoint}/v1/${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(request) });
      expect(json.status).toBe(502);
      const stream = await fetch(`${run.endpoint}/v1/${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ ...request, stream: true }) });
      const events = parseSse(await stream.text());
      expect(events.some((event) => event.data.error || event.data.type === "error" || event.data.type === "response.failed")).toBe(true);
      expect(events.some((event) => event.data.type === "response.completed" || event.data.choices?.some((choice: any) => choice.finish_reason === "stop"))).toBe(false);
    }
    expect(run.requests()).toHaveLength(4);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("managed Responses tool outputs keep explicit image and PDF detail", async () => {
  const run = await NativeHttpRun.start("responses", [reply("responses", 1)], (uri) => {
    const config = routing(uri);
    for (const provider of Object.values(config.providers)) for (const model of provider.models) model.capabilities.push("tools");
    return config;
  });
  try {
    const client = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const pdf = await client.files.create({ file: new File([PDF], "report.pdf"), purpose: "user_data" });
    const image = await client.files.create({ file: new File([Buffer.from(IMAGE, "base64")], "image.png"), purpose: "user_data" });
    const input = [ { type: "function_call", call_id: "call_1", name: "read", arguments: "{}" }, { type: "function_call_output", call_id: "call_1", output: [{ type: "input_image", file_id: image.id, detail: "high" }, { type: "input_file", file_id: pdf.id, detail: "low" }] } ];
    const call = (model: string, value = input) => fetch(`${run.endpoint}/v1/responses`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model, input: value }) });
    const accepted = await call("responses/one");
    expect(accepted.status, await accepted.text()).toBe(200);
    const output = run.requests()[0].body.input.find((item: any) => item.type === "function_call_output").output;
    expect(output[0]).toMatchObject({ type: "input_image", detail: "high", image_url: `data:image/png;base64,${IMAGE}` });
    expect(output[1]).toMatchObject({ type: "input_file", detail: "low" });
    expect((await call("messages/one")).status).toBe(400);
    expect((await call("chat_completions/one")).status).toBe(400);
    const invalid = structuredClone(input);
    invalid[1].output![0].detail = "unknown";
    expect((await call("responses/one", invalid)).status).toBe(400);
    const text = await client.files.create({ file: new File(["text"], "detail.txt"), purpose: "user_data" });
    const textDetail = structuredClone(input); textDetail[1].output = [{ type: "input_file", file_id: text.id, detail: "high" }];
    expect((await call("responses/one", textDetail)).status).toBe(400);
    const named = structuredClone(input); named[1].output![1].filename = "explicit.pdf";
    expect((await call("responses/one", named)).status).toBe(400);
    const cache = structuredClone(input); cache[1].output![1].prompt_cache_breakpoint = { mode: "explicit" };
    expect((await call("responses/one", cache)).status).toBe(400);
    expect(run.requests()).toHaveLength(1);
  } finally { await run.dispose(); }
});

test("Chat tool media excludes plain text and still accepts inline PDF", async () => {
  const run = await NativeHttpRun.start("responses", [reply("chat_completions", 1)], (uri) => {
    const config = routing(uri);
    for (const provider of Object.values(config.providers)) for (const model of provider.models) model.capabilities.push("tools");
    return config;
  });
  try {
    const client = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local", maxRetries: 0 });
    const text = await client.files.create({ file: new File(["original text"], "report.txt"), purpose: "user_data" });
    const pdf = await client.files.create({ file: new File([PDF], "report.pdf"), purpose: "user_data" });
    const call = (id: string) => fetch(`${run.endpoint}/v1/responses`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ model: "chat_completions/one", input: [{ type: "function_call", call_id: "call_1", name: "read", arguments: "{}" }, { type: "function_call_output", call_id: "call_1", output: [{ type: "input_file", file_id: id }] }] }) });
    expect((await call(text.id)).status).toBe(400);
    const accepted = await call(pdf.id);
    expect(accepted.status, await accepted.text()).toBe(200);
    expect(run.requests()).toHaveLength(1);
    expect(JSON.stringify(run.requests()[0].body)).toContain(Buffer.from(PDF).toString("base64"));
  } finally { await run.dispose(); }
});
