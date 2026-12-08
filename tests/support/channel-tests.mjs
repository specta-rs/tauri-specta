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

    test(`${name} semantic channels allow a handler to be set after the call`, async () => {
      mockIPC(() => {});
      const channel = new Channel();
      await api.commands.streamUrls(channel);
      const values = [];
      const handler = (payload) => values.push(payload.url);
      channel.onmessage = handler;
      assert.equal(channel.onmessage, handler);
      send(channel, { url: "https://example.com/" }, 0);
      assert.ok(values[0] instanceof URL);
      assert.equal(values[0].hostname, "example.com");
      assert.equal(window.__TAURI_INTERNALS__.callbacks.size, 1);
    });

    test(`${name} plain channels are passed through untouched`, async () => {
      let sent;
      mockIPC((_command, args) => { sent = args.channel; });
      const values = [];
      const handler = (value) => values.push(value.url);
      const channel = new Channel(handler);
      await api.commands.plainUrls(channel);
      assert.equal(sent, channel);
      assert.equal(channel.onmessage, handler);
      assert.equal(Object.getOwnPropertyDescriptor(channel, "onmessage"), undefined);
      send(channel, { url: "https://example.com/" }, 0);
      assert.deepEqual(values, ["https://example.com/"]);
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

    test(`${name} handlers run with the channel as \`this\``, async () => {
      // Tauri calls the handler as a method of the channel, so a `function` handler
      // can reach it through `this`. The mapping keeps that for every way to set one.
      mockIPC(() => {});
      const seen = [];
      function handler(payload) { seen.push([this, payload.url]); }

      const constructed = new Channel(handler);
      await api.commands.streamUrls(constructed);
      send(constructed, { url: "https://constructed.example/" }, 0);

      const late = new Channel();
      await api.commands.streamUrls(late);
      late.onmessage = handler;
      send(late, { url: "https://late.example/" }, 0);

      const frozen = Object.freeze(new Channel(handler));
      await api.commands.streamUrls(frozen);
      send(frozen, { url: "https://frozen.example/" }, 0);

      assert.deepEqual(seen.map(([self]) => self), [constructed, late, frozen]);
      assert.ok(seen.every(([, url]) => url instanceof URL));
    });

    test(`${name} a channel without a handler drops messages like Tauri's default`, async () => {
      mockIPC(() => {});
      const plain = new Channel();
      const channel = new Channel();
      await api.commands.streamUrls(channel);
      // Tauri installs a no-op handler; the mapping reports that same function.
      assert.equal(typeof channel.onmessage, "function");
      assert.equal(channel.onmessage.length, plain.onmessage.length);

      const uncaught = [];
      process.setUncaughtExceptionCaptureCallback((error) => uncaught.push(error));
      try {
        send(channel, { url: "https://example.com/" }, 0);
        await new Promise((resolve) => setImmediate(resolve));
      } finally {
        process.setUncaughtExceptionCaptureCallback(null);
      }
      assert.deepEqual(uncaught, []);
      end(channel, 1);
      assert.equal(window.__TAURI_INTERNALS__.callbacks.has(channel.id), false);
    });

    test(`${name} a non-function handler fails like it does on a plain channel`, async () => {
      // Tauri stores whatever is assigned, so a message to an `undefined` handler throws
      // inside its delivery, is reported asynchronously, and later messages still arrive.
      mockIPC(() => {});
      const run = async (channel, command) => {
        await command(channel);
        channel.onmessage = undefined;
        const readBack = channel.onmessage;
        const values = [];
        const uncaught = [];
        process.setUncaughtExceptionCaptureCallback((error) => uncaught.push(error));
        try {
          send(channel, { url: "https://first.example/" }, 0);
          channel.onmessage = (payload) => values.push(payload.url);
          send(channel, { url: "https://second.example/" }, 1);
          await new Promise((resolve) => setImmediate(resolve));
        } finally {
          process.setUncaughtExceptionCaptureCallback(null);
        }
        return { readBack, values, uncaught };
      };

      const plain = await run(new Channel(), api.commands.plainUrls);
      const mapped = await run(new Channel(), api.commands.streamUrls);
      assert.equal(plain.readBack, undefined);
      assert.equal(mapped.readBack, undefined);
      assert.equal(plain.uncaught.length, 1);
      assert.equal(mapped.uncaught.length, 1);
      assert.ok(mapped.uncaught[0] instanceof TypeError);
      assert.deepEqual(plain.values, ["https://second.example/"]);
      assert.equal(mapped.values.length, 1);
      assert.ok(mapped.values[0] instanceof URL);
      assert.equal(mapped.values[0].hostname, "second.example");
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
      // Configurable like the prototype accessor it shadows, so test spies that
      // redefine `onmessage` work the same as on a plain channel.
      assert.equal(Object.getOwnPropertyDescriptor(channel, "onmessage").configurable, true);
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
  }
}
