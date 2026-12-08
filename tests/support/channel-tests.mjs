import assert from "node:assert/strict";
import { webcrypto } from "node:crypto";
import { afterEach, test } from "node:test";

// The caller supplies its own installed Tauri API, so these tests exercise the
// same generated runtime against v2 and v3 without accidentally importing v2.
export function channelTests({ Channel, mockIPC, clearMocks }, ts, js) {
  globalThis.window = { crypto: webcrypto };
  afterEach(() => clearMocks());

  // Rust sends a message or its end marker to the callback the real Channel class
  // registered with Tauri's callback machinery; nothing here fakes the class itself.
  const send = (channel, message, index) =>
    window.__TAURI_INTERNALS__.callbacks.get(channel.id)({ message, index });
  const end = (channel, index) =>
    window.__TAURI_INTERNALS__.callbacks.get(channel.id)({ end: true, index });

  for (const [name, api] of [["TypeScript", ts], ["JSDoc", js]]) {
    test(`${name} semantic channels preserve id, ordering, and cleanup`, async () => {
      let sent;
      mockIPC((_command, args) => { sent = args.channel; });
      const values = [];
      const channel = new Channel((payload) => values.push(payload.url));
      const id = channel.id;
      const wireId = channel.toJSON();
      await api.commands.streamUrls(channel);
      assert.equal(sent, channel);
      assert.equal(channel.id, id);
      assert.equal(channel.toJSON(), wireId);
      assert.equal(window.__TAURI_INTERNALS__.callbacks.size, 1);

      const send = window.__TAURI_INTERNALS__.callbacks.get(id);
      send({ index: 1, message: { url: "https://second.example/" } });
      send({ index: 0, message: { url: "https://first.example/" } });
      assert.deepEqual(values.map((url) => url.hostname), ["first.example", "second.example"]);
      assert.ok(values.every((url) => url instanceof URL));
      send({ index: 2, end: true });
      assert.equal(window.__TAURI_INTERNALS__.callbacks.size, 0);
    });

    test(`${name} semantic channels allow late handlers and remapping without stacking`, async () => {
      mockIPC(() => {});
      const OriginalURL = globalThis.URL;
      let transforms = 0;
      globalThis.URL = class extends OriginalURL {
        constructor(value) { super(value); transforms++; }
      };
      try {
        const channel = new Channel();
        await api.commands.streamUrls(channel);
        const values = [];
        const handler = (payload) => values.push(payload.url);
        channel.onmessage = handler;
        assert.equal(channel.onmessage, handler);
        await api.commands.streamUrls(channel);
        // A different generated module must also replace, not stack, transforms.
        await (api === ts ? js : ts).commands.streamUrls(channel);
        window.__TAURI_INTERNALS__.callbacks.get(channel.id)({
          index: 0, message: { url: "https://example.com/" },
        });
        assert.equal(transforms, 1);
        assert.equal(values[0].hostname, "example.com");
        assert.equal(window.__TAURI_INTERNALS__.callbacks.size, 1);
      } finally {
        globalThis.URL = OriginalURL;
      }
    });

    test(`${name} mapped channels retain their mapping; plain contracts need a fresh channel`, async () => {
      mockIPC(() => {});
      const values = [];
      const mapped = new Channel((value) => values.push(value.url));
      await api.commands.streamUrls(mapped);
      // Deliberately mixing contracts demonstrates the documented restriction:
      // a plain command does not reset the mapping on an existing channel.
      await api.commands.plainUrls(mapped);
      window.__TAURI_INTERNALS__.callbacks.get(mapped.id)({
        index: 0, message: { url: "https://example.com/" },
      });
      assert.ok(values[0] instanceof URL);

      const fresh = new Channel((value) => values.push(value.url));
      await api.commands.plainUrls(fresh);
      window.__TAURI_INTERNALS__.callbacks.get(fresh.id)({
        index: 0, message: { url: "https://example.com/" },
      });
      assert.equal(values[1], "https://example.com/");
    });

    test(`${name} channels keep their identity, id, and user handler`, async () => {
      const sent = [];
      mockIPC((_command, args) => { sent.push(args); });

      const constructedValues = [];
      const constructedHandler = (payload) => constructedValues.push(payload.url);
      const constructed = new Channel(constructedHandler);
      const originalId = constructed.id;
      const originalWire = constructed.toJSON();
      await api.commands.streamUrls(constructed);
      assert.equal(sent[0].channel, constructed);
      assert.equal(constructed.onmessage, constructedHandler);
      assert.equal(constructed.id, originalId);
      assert.equal(constructed.toJSON(), originalWire);
      // The id Tauri addresses through the serialized argument is the channel's own id.
      assert.equal(JSON.stringify(sent[0]), JSON.stringify({ channel: `__CHANNEL__:${originalId}` }));
      send(constructed, { url: "https://example.com/" }, 0);
      assert.ok(constructedValues[0] instanceof URL);
      assert.equal(constructedValues[0].hostname, "example.com");
      end(constructed, 1);
      assert.equal(window.__TAURI_INTERNALS__.callbacks.has(constructed.id), false);

      const preCallValues = [];
      const preCall = new Channel();
      const preCallHandler = (payload) => preCallValues.push(payload.url);
      preCall.onmessage = preCallHandler;
      await api.commands.streamUrls(preCall);
      assert.equal(preCall.onmessage, preCallHandler);
      send(preCall, { url: "https://example.com/" }, 0);
      assert.ok(preCallValues[0] instanceof URL);
    });

    test(`${name} handlers can be set or replaced while messages are arriving`, async () => {
      mockIPC(() => {});
      const channel = new Channel();
      await api.commands.streamUrls(channel);

      const firstValues = [];
      const first = (payload) => firstValues.push(payload.url);
      channel.onmessage = first;
      send(channel, { url: "https://first.example/" }, 0);

      const secondValues = [];
      const second = (payload) => secondValues.push(payload.url);
      channel.onmessage = second;
      assert.equal(channel.onmessage, second);
      send(channel, { url: "https://second.example/" }, 1);

      assert.equal(firstValues.length, 1);
      assert.ok(firstValues[0] instanceof URL);
      assert.equal(firstValues[0].hostname, "first.example");
      assert.equal(secondValues.length, 1);
      assert.ok(secondValues[0] instanceof URL);
      assert.equal(secondValues[0].hostname, "second.example");
    });

    test(`${name} a throwing handler does not stop later messages`, async () => {
      mockIPC(() => {});
      const values = [];
      let calls = 0;
      const channel = new Channel((payload) => {
        calls += 1;
        if (calls === 1) throw new Error("handler boom");
        values.push(payload.url);
      });
      await api.commands.streamUrls(channel);

      // Tauri rethrows a handler failure asynchronously. The capture callback takes
      // it before the test runner can report the deliberate throw as a crash.
      const uncaught = [];
      process.setUncaughtExceptionCaptureCallback((error) => uncaught.push(error));
      try {
        send(channel, { url: "https://first.example/" }, 0);
        send(channel, { url: "https://second.example/" }, 1);
        await new Promise((resolve) => setImmediate(resolve));
      } finally {
        process.setUncaughtExceptionCaptureCallback(null);
      }

      assert.equal(calls, 2);
      assert.equal(values.length, 1);
      assert.ok(values[0] instanceof URL);
      assert.equal(values[0].hostname, "second.example");
      assert.equal(uncaught.length, 1);
      assert.match(uncaught[0].message, /handler boom/);
    });

    test(`${name} mapping leaves enumeration and serialization unchanged`, async () => {
      mockIPC(() => {});
      const channel = new Channel();
      const before = {
        keys: Object.keys(channel),
        spread: { ...channel },
        json: JSON.stringify(channel),
      };
      await api.commands.streamUrls(channel);
      assert.deepEqual(Object.keys(channel), before.keys);
      assert.deepEqual({ ...channel }, before.spread);
      assert.equal(JSON.stringify(channel), before.json);
      // The property the mapping adds is non-enumerable, which is what keeps the
      // three checks above identical to a plain Tauri channel.
      assert.equal(Object.getOwnPropertyDescriptor(channel, "onmessage").enumerable, false);
    });

    test(`${name} frozen and sealed channels work for the handler set before the call`, async () => {
      mockIPC(() => {});
      for (const [label, lock] of [["frozen", Object.freeze], ["sealed", Object.seal]]) {
        const values = [];
        const handler = (payload) => values.push(payload.url);
        const channel = new Channel(handler);
        lock(channel);
        await api.commands.streamUrls(channel);
        // A non-extensible channel has no room for the accessor, so `onmessage`
        // reads back the wrapper the fallback installed rather than the handler.
        assert.equal(typeof channel.onmessage, "function", label);
        send(channel, { url: `https://${label}.example/` }, 0);
        assert.equal(values.length, 1, label);
        assert.ok(values[0] instanceof URL, label);
        assert.equal(values[0].hostname, `${label}.example`);
      }
    });

    test(`${name} a later handler on a frozen channel bypasses the transform`, async () => {
      // Documented limit of the fallback: without an own accessor there is nothing
      // to intercept a handler assigned after the call, so it sees the raw value.
      mockIPC(() => {});
      const channel = new Channel();
      Object.freeze(channel);
      await api.commands.streamUrls(channel);
      const values = [];
      channel.onmessage = (payload) => values.push(payload.url);
      send(channel, { url: "https://example.com/" }, 0);
      assert.deepEqual(values, ["https://example.com/"]);
    });

    test(`${name} registering again on a frozen channel replaces the transform`, async () => {
      mockIPC(() => {});
      const OriginalURL = globalThis.URL;
      let transforms = 0;
      globalThis.URL = class extends OriginalURL {
        constructor(value) { super(value); transforms += 1; }
      };
      try {
        const values = [];
        const handler = (payload) => values.push(payload.url);
        const channel = new Channel(handler);
        await api.commands.streamUrls(channel);
        Object.freeze(channel);
        // Same module, then the other generated module. Both must find the accessor
        // installed before the freeze and update it, not nest another wrapper.
        await api.commands.streamUrls(channel);
        await (api === ts ? js : ts).commands.streamUrls(channel);
        assert.equal(channel.onmessage, handler);
        send(channel, { url: "https://example.com/" }, 0);
        assert.equal(transforms, 1);
        assert.equal(values.length, 1);
        assert.ok(values[0] instanceof URL);
      } finally {
        globalThis.URL = OriginalURL;
      }
    });

    test(`${name} registering twice on an already frozen channel replaces the transform`, async () => {
      mockIPC(() => {});
      const OriginalURL = globalThis.URL;
      let transforms = 0;
      globalThis.URL = class extends OriginalURL {
        constructor(value) { super(value); transforms += 1; }
      };
      try {
        const values = [];
        const handler = (payload) => values.push(payload.url);
        const channel = new Channel(handler);
        Object.freeze(channel);
        // The fallback registers a wrapper instead of an accessor; both modules must
        // recognise that wrapper and reuse its handler rather than wrapping it again.
        await api.commands.streamUrls(channel);
        await api.commands.streamUrls(channel);
        await (api === ts ? js : ts).commands.streamUrls(channel);
        send(channel, { url: "https://example.com/" }, 0);
        assert.equal(transforms, 1);
        assert.equal(values.length, 1);
        assert.ok(values[0] instanceof URL);
      } finally {
        globalThis.URL = OriginalURL;
      }
    });
  }
}
