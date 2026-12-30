#!/usr/bin/env node
// Official MCP TypeScript SDK conformance check for thandy-mcp.
//
// Usage:
//   node scripts/mcp-conformance.mjs [--bin target/debug/thandy-mcp]
//
// The SDK is resolved from MCP_SDK_PATH or an existing npm/npx cache so the
// repository does not need a JavaScript dependency tree. If the SDK is not
// installed locally the script exits with status 2 so callers can skip it.

import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import process from 'node:process';
import { pathToFileURL } from 'node:url';

function parseArgs(argv) {
  const options = {
    bin: process.env.THANDY_MCP_BIN || 'target/debug/thandy-mcp',
  };
  for (let index = 0; index < argv.length; index += 1) {
    if (argv[index] === '--bin' && argv[index + 1]) {
      options.bin = argv[++index];
    }
  }
  return options;
}

function findSdkClient() {
  const explicit = process.env.MCP_SDK_PATH;
  const roots = [];
  if (explicit) {
    roots.push(
      path.resolve(explicit, 'dist/esm/client/index.js'),
      path.resolve(explicit, 'node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js'),
      path.resolve(explicit),
    );
  }
  const npxCache = path.join(os.homedir(), '.npm', '_npx');
  if (fs.existsSync(npxCache)) {
    for (const entry of fs.readdirSync(npxCache)) {
      roots.push(
        path.join(
          npxCache,
          entry,
          'node_modules',
          '@modelcontextprotocol',
          'sdk',
          'dist',
          'esm',
          'client',
          'index.js',
        ),
      );
    }
  }
  return roots.find((candidate) => fs.existsSync(candidate));
}

function assert(condition, message) {
  if (!condition) {
    throw new Error(`conformance assertion failed: ${message}`);
  }
}

function structured(result) {
  return result.structuredContent ?? {};
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const bin = path.resolve(options.bin);
  if (!fs.existsSync(bin)) {
    throw new Error(`thandy-mcp binary not found at ${bin}; build it first`);
  }
  const sdkClientPath = findSdkClient();
  if (!sdkClientPath) {
    console.error('official MCP SDK not found (set MCP_SDK_PATH); skipping');
    process.exit(2);
  }
  const sdkRoot = path.resolve(path.dirname(sdkClientPath), '..', '..', '..');
  const { Client } = await import(pathToFileURL(sdkClientPath).href);
  const { StdioClientTransport } = await import(
    pathToFileURL(path.join(sdkRoot, 'dist/esm/client/stdio.js')).href
  );

  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'thandy-mcp-conformance-'));
  const httpServer = http.createServer((request, response) => {
    response.writeHead(200, { 'content-type': 'application/json' });
    response.end(JSON.stringify({ ok: true, path: request.url }));
  });
  await new Promise((resolve) => httpServer.listen(0, '127.0.0.1', resolve));
  const httpPort = httpServer.address().port;

  const transports = [];
  const makeClient = async (extraArgs) => {
    const transport = new StdioClientTransport({
      command: bin,
      args: ['--data-dir', dataDir, '--stdio', '--rate-limit', '0', ...extraArgs],
      stderr: 'ignore',
    });
    transports.push(transport);
    const client = new Client(
      { name: 'thandy-official-sdk-conformance', version: '1.0.0' },
      { capabilities: {} },
    );
    await client.connect(transport);
    return client;
  };

  try {
    const client = await makeClient([]);
    const serverInfo = client.getServerVersion();
    const capabilities = client.getServerCapabilities();
    assert(serverInfo?.name === 'thandy-mcp', 'serverInfo.name is thandy-mcp');
    assert(capabilities?.tools, 'tools capability advertised');
    assert(capabilities?.resources, 'resources capability advertised');
    assert(capabilities?.prompts, 'prompts capability advertised');
    const ping = await client.ping();
    assert(ping !== undefined, 'ping returns');

    // Pagination: 115 tools at page limit 50 must traverse multiple pages.
    const toolNames = [];
    let cursor;
    let pages = 0;
    do {
      const page = await client.listTools(cursor ? { cursor } : {});
      pages += 1;
      toolNames.push(...page.tools.map((tool) => tool.name));
      cursor = page.nextCursor;
    } while (cursor);
    assert(pages >= 2, `tools/list paginates (observed ${pages} pages)`);
    assert(toolNames.includes('workspace.list'), 'workspace.list exposed');
    assert(toolNames.includes('request.send'), 'request.send exposed');
    assert(toolNames.includes('secret.set'), 'secret.set exposed');
    assert(new Set(toolNames).size === toolNames.length, 'tool names are unique');

    const resourceList = await client.listResources({});
    assert(
      resourceList.resources.some((resource) => resource.uri.startsWith('thandy://docs/')),
      'resource listing exposes docs resources',
    );
    const docs = await client.readResource({ uri: 'thandy://docs/variable-precedence' });
    assert(docs.contents[0]?.mimeType === 'text/markdown', 'docs resource is Markdown');
    assert(
      typeof docs.contents[0]?.text === 'string' && docs.contents[0].text.length > 0,
      'docs resource has text content',
    );

    const promptList = await client.listPrompts({});
    const promptNames = promptList.prompts.map((prompt) => prompt.name);
    assert(promptNames.includes('debug-failed-request'), 'debug-failed-request prompt');
    assert(promptNames.includes('review-secrets'), 'review-secrets prompt');
    const prompt = await client.getPrompt({ name: 'review-secrets', arguments: {} });
    assert(prompt.messages.length > 0, 'review-secrets returns a message');

    // End-to-end project flow through the official client.
    const created = await client.callTool({
      name: 'workspace.create',
      arguments: { name: 'Conformance' },
    });
    assert(created.isError === false, 'workspace.create succeeds');
    const workspaceId = structured(created).id;
    assert(typeof workspaceId === 'string', 'workspace.create returns an id');

    const workspaceResource = await client.readResource({
      uri: `thandy://workspace/${workspaceId}`,
    });
    assert(
      workspaceResource.contents[0]?.mimeType === 'application/json',
      'workspace resource uses JSON MIME type',
    );
    const workspacePackage = await client.readResource({
      uri: `thandy://workspace/${workspaceId}/package`,
    });
    assert(
      workspacePackage.contents[0]?.mimeType === 'application/vnd.thandy.package+json',
      'workspace package resource uses package MIME type',
    );
    const templates = await client.listResourceTemplates({});
    assert(
      templates.resourceTemplates.some(
        (template) => template.uriTemplate === 'thandy://workspace/{id}/package',
      ),
      'workspace package template is advertised',
    );

    const collection = await client.callTool({
      name: 'collection.create',
      arguments: { workspace_id: workspaceId, name: 'Loopback' },
    });
    assert(collection.isError === false, 'collection.create succeeds');
    const collectionId = structured(collection).id;

    const request = await client.callTool({
      name: 'request.create',
      arguments: {
        collection_id: collectionId,
        name: 'Echo',
        method: 'GET',
        url: `http://127.0.0.1:${httpPort}/echo`,
      },
    });
    assert(request.isError === false, 'request.create succeeds');
    const requestId = structured(request).id;

    const progress = [];
    const sent = await client.callTool(
      { name: 'request.send', arguments: { request_id: requestId } },
      undefined,
      {
        resetTimeoutOnProgress: true,
        onprogress: (update) => progress.push(update),
      },
    );
    assert(sent.isError === false, 'request.send succeeds');
    assert(structured(sent).ok === true, 'request.send reports ok');
    assert(progress.length > 0, 'request.send emits progress notifications');
    assert(
      progress.every((update) => typeof update.progress === 'number'),
      'progress notifications carry numeric progress',
    );

    const history = await client.callTool({ name: 'history.list', arguments: {} });
    assert(history.isError === false, 'history.list succeeds');
    assert(
      structured(history).executions.some(
        (execution) => execution.action_id === requestId && execution.status === 200,
      ),
      'execution history records the sent request',
    );

    // Structured JSON-RPC errors remain typed through the SDK.
    let invalidUuidCode = null;
    try {
      await client.callTool({
        name: 'request.get',
        arguments: { request_id: 'not-a-uuid' },
      });
    } catch (error) {
      invalidUuidCode = error?.code ?? null;
    }
    assert(invalidUuidCode === -32602, `invalid UUID returns -32602 (got ${invalidUuidCode})`);

    // Capability negotiation: a read-only session is denied mutations.
    const readOnly = await makeClient(['--scopes', 'read']);
    let capabilityCode = null;
    try {
      await readOnly.callTool({
        name: 'workspace.create',
        arguments: { name: 'Denied' },
      });
    } catch (error) {
      capabilityCode = error?.code ?? null;
    }
    assert(capabilityCode === -32001, `read-only mutation returns -32001 (got ${capabilityCode})`);
    const readList = await readOnly.callTool({ name: 'workspace.list', arguments: {} });
    assert(readList.isError === false, 'read-only session can read workspaces');
    await readOnly.close();

    console.log(
      JSON.stringify(
        {
          ok: true,
          sdk: JSON.parse(fs.readFileSync(path.join(sdkRoot, 'package.json'), 'utf8')).version,
          server: serverInfo,
          protocolVersion: 'negotiated-by-sdk',
          pages,
          tools: toolNames.length,
          resources: resourceList.resources.length,
          prompts: promptNames.length,
          progressNotifications: progress.length,
        },
        null,
        2,
      ),
    );
  } finally {
    await Promise.allSettled(transports.map((transport) => transport.close()));
    await new Promise((resolve) => httpServer.close(resolve));
    fs.rmSync(dataDir, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error?.stack || String(error));
  process.exit(1);
});
