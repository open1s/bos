// Ferris Process capability-provider SDK (Node.js / TypeScript).
//
// Implements protocol version 1.0 of the BSH Ferris capability provider
// contract over newline-delimited JSON-RPC 2.0. The host remains authoritative
// for schema, permission, quota and artifact checks.
//
// Example:
//
//   import { CapabilityProvider, runProcessProvider } from './ferris_capability.mjs';
//
//   class Images extends CapabilityProvider {
//     descriptors(handler) {
//       return [/* shared capability descriptor JSON */];
//     }
//     async invoke(handler, capability, operation, input, context, events) {
//       events.started();
//       const artifact = await events.artifactUpload('image/png', Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
//       const output = { content: [{ type: 'artifact', artifact }], structured: null, usage: null };
//       events.completed(output);
//       return output;
//     }
//   }
//   runProcessProvider(new Images());

import readline from 'node:readline';

export const PROTOCOL_VERSION = '1';
const MAX_CHUNK = 64 * 1024;

export class CapabilityEventSink {
  constructor(emit, artifactCall, invocationId, context) {
    this.emit = emit;
    this.artifactCall = artifactCall;
    this.invocationId = invocationId;
    this.context = context;
    this.sequence = 0;
  }

  event(event) {
    this.sequence += 1;
    this.emit({
      jsonrpc: '2.0',
      method: '$/capability.event',
      params: { invocationId: this.invocationId, sequence: this.sequence, event },
    });
  }

  started() { this.event({ type: 'started' }); }

  progress({ fraction, completed, total, unit, message } = {}) {
    const event = { type: 'progress' };
    for (const [key, value] of Object.entries({ fraction, completed, total, unit, message })) {
      if (value !== undefined && value !== null) event[key] = value;
    }
    this.event(event);
  }

  outputChunk(sequence, contentType, data) {
    this.event({ type: 'output_chunk', sequence, content_type: contentType, data: Array.from(data) });
  }

  artifactAvailable(artifact) { this.event({ type: 'artifact_available', artifact }); }
  warning(code, message) { this.event({ type: 'warning', code, message }); }
  completed(output) { this.event({ type: 'completed', output }); }
  failed(code, message, retryable = false) { this.event({ type: 'failed', code, message, retryable }); }
  cancelled() { this.event({ type: 'cancelled' }); }
  timedOut() { this.event({ type: 'timed_out' }); }

  async artifactUpload(mediaType, data, expiresAtMs = null) {
    const bytes = Buffer.isBuffer(data) ? data : Buffer.from(data);
    const raw = await this.artifactCall('host/artifact_upload', {
      media_type: mediaType,
      data_base64: bytes.toString('base64'),
      expires_at_ms: expiresAtMs,
    });
    return JSON.parse(raw);
  }

  async artifactRead(artifactId) {
    const chunks = [];
    let offset = 0;
    for (;;) {
      const result = await this.artifactCall('host/artifact_read', {
        artifact_id: artifactId,
        offset,
        max_bytes: MAX_CHUNK,
      });
      const chunk = Buffer.from(result.data_base64, 'base64');
      chunks.push(chunk);
      if (result.done) return Buffer.concat(chunks);
      if (chunk.length === 0) throw new Error('host returned an empty artifact chunk without done');
      offset += chunk.length;
    }
  }
}

export class CapabilityProvider {
  descriptors(_handler) { throw new Error('descriptors is not implemented'); }
  async invoke(_handler, _capability, _operation, _input, _context, _events) {
    throw new Error('invoke is not implemented');
  }
  async cancel(_invocationId) { return false; }
}

export function runProcessProvider(provider) {
  const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const pendingArtifacts = new Map();
  const inbox = [];
  let inboxWaiter = null;
  let artifactSequence = 0;
  let closed = false;
  let resolveDone;
  const done = new Promise((resolve) => { resolveDone = resolve; });

  const emit = (message) => {
    process.stdout.write(`${JSON.stringify(message)}\n`);
  };

  const pushInbox = (message) => {
    if (inboxWaiter) {
      const waiter = inboxWaiter;
      inboxWaiter = null;
      waiter(message);
    } else {
      inbox.push(message);
    }
  };

  const nextInbox = () => {
    if (inbox.length > 0) return Promise.resolve(inbox.shift());
    return new Promise((resolve) => { inboxWaiter = resolve; });
  };

  input.on('line', (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    let message;
    try {
      message = JSON.parse(trimmed);
    } catch {
      emit({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'invalid JSON' } });
      return;
    }
    if (message.id !== undefined && message.id !== null && pendingArtifacts.has(message.id)) {
      const waiter = pendingArtifacts.get(message.id);
      pendingArtifacts.delete(message.id);
      waiter(message);
      return;
    }
    pushInbox(message);
  });

  input.on('close', () => {
    closed = true;
    pushInbox({ __closed: true });
    for (const waiter of pendingArtifacts.values()) {
      waiter({ error: { message: 'the host closed stdin during an artifact call' } });
    }
    pendingArtifacts.clear();
  });

  const artifactCall = (method, params) => new Promise((resolve, reject) => {
    if (closed) {
      reject(new Error('the host closed stdin'));
      return;
    }
    artifactSequence += 1;
    const requestId = `sdk-artifact-${artifactSequence}`;
    const timer = setTimeout(() => {
      pendingArtifacts.delete(requestId);
      reject(new Error(`host artifact call ${method} timed out`));
    }, 30000);
    pendingArtifacts.set(requestId, (message) => {
      clearTimeout(timer);
      if (message.error) {
        reject(new Error(message.error.message ?? 'host artifact error'));
      } else {
        resolve(message.result);
      }
    });
    emit({ jsonrpc: '2.0', id: requestId, method, params });
  });

  const handleInvoke = async (requestId, params) => {
    const context = params.context ?? {};
    const invocationId = context.invocation_id ?? '';
    const sink = new CapabilityEventSink(emit, artifactCall, invocationId, context);
    try {
      const output = await provider.invoke(
        params.handler ?? '',
        params.capability ?? '',
        params.operation ?? null,
        params.input ?? {},
        context,
        sink,
      );
      emit({ jsonrpc: '2.0', id: requestId, result: output });
    } catch (error) {
      sink.failed('provider_failed', String(error));
      emit({ jsonrpc: '2.0', id: requestId, error: { code: -32000, message: String(error) } });
    }
  };

  (async () => {
    for (;;) {
      const message = await nextInbox();
      if (!message || message.__closed) break;
      const method = message.method;
      const params = message.params ?? {};
      if (method === null || method === undefined) continue;
      if (method === 'initialize') {
        emit({
          jsonrpc: '2.0',
          id: message.id,
          result: {
            protocolVersion: '1.0',
            capabilityProtocol: PROTOCOL_VERSION,
            token: params.token ?? null,
          },
        });
      } else if (method === 'capability/describe') {
        try {
          emit({
            jsonrpc: '2.0',
            id: message.id,
            result: { descriptors: provider.descriptors(params.handler ?? '') },
          });
        } catch (error) {
          emit({ jsonrpc: '2.0', id: message.id, error: { code: -32603, message: String(error) } });
        }
      } else if (method === 'capability/invoke') {
        void handleInvoke(message.id, params);
      } else if (method === '$/capability.cancel') {
        const invocationId = params.invocationId ?? '';
        void Promise.resolve(provider.cancel(invocationId)).then((called) => {
          emit({
            jsonrpc: '2.0',
            method: '$/capability.cancelled',
            params: { invocationId, cancelled: Boolean(called) },
          });
        });
      } else if (method === 'shutdown') {
        emit({ jsonrpc: '2.0', id: message.id, result: {} });
        resolveDone();
        return;
      } else if (message.id !== undefined && message.id !== null) {
        emit({ jsonrpc: '2.0', id: message.id, error: { code: -32601, message: 'method not found' } });
      }
    }
    resolveDone();
  })();

  return done;
}
