// Executes the extension shipped with 0.4.51 (startup schema 2; it reads the core claim and
// cancel records) against a session the current Rust code drives. Every record it reads is
// the one Rust left in the session directory: this harness stages nothing. The sandbox's
// process has no platform, so the fixture's Windows input branch is off on every host.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { join } from "node:path";
import vm from "node:vm";

const directory = process.argv[2];
const phase = process.argv[3];
const source = fs.readFileSync(join(directory, "extension.js"), "utf8")
  .replace(/^import .*;\n/gm, "")
  .replace("export default function (pi)", "function install(pi)");
const inputs = JSON.parse(fs.readFileSync(join(directory, "inputs.json"), "utf8"));
const fixtures = [];
const ACCEPTED = "pi-cancel-accepted.json";

function fixture(name) {
  const dir = join(directory, name);
  const record = inputs[name][0];
  const handlers = new Map();
  const timers = new Map();
  const payloads = [];
  let nextTimer = 0;
  let aborts = 0;
  let acceptedWrites = 0;
  const context = vm.createContext({
    process: { env: { AGENT_BRIDGE_NATIVE_SESSION_DIR: dir, AGENT_BRIDGE_EXECUTABLE: "fake" }, pid: 1 },
    join, Buffer, TextDecoder, createHash,
    readFileSync: fs.readFileSync, unlinkSync: fs.unlinkSync, writeFileSync: fs.writeFileSync,
    lstatSync: fs.lstatSync, openSync: fs.openSync, fstatSync: fs.fstatSync,
    readSync: fs.readSync, closeSync: fs.closeSync,
    renameSync(from, to) {
      if (to.endsWith(ACCEPTED)) acceptedWrites += 1;
      fs.renameSync(from, to);
    },
    spawnSync(_executable, _args, options) {
      payloads.push(JSON.parse(options.input));
      return { status: 0 };
    },
    setInterval(callback, delay) {
      assert.equal(delay, 200);
      timers.set(++nextTimer, callback);
      return nextTimer;
    },
    clearInterval(id) { timers.delete(id); },
  });
  vm.runInContext(source, context);
  context.install({ on(event, callback) { handlers.set(event, callback); } });
  const ctx = {
    abort() { aborts += 1; },
    sessionManager: { getSessionId: () => `pi-${name}`, getLeafId: () => `leaf-${name}` },
    ui: { notify() {} },
  };
  const emit = async (event, payload = {}) => handlers.get(event)?.(payload, ctx);
  const tick = () => { for (const callback of [...timers.values()]) callback(); };
  fixtures.push({ name, payloads });
  return { dir, record, emit, tick, timers, payloads, counts: () => [aborts, acceptedWrites] };
}

// One extension instance across a release: it runs the correlated turn to its settlement,
// TAB releases the Claim (the removal below stands in for the real release, which the other
// fixture goes through in Rust), and the same instance is given the settled marker again.
const SAME_INSTANCE = "schema_two_same_instance";

for (const name of Object.keys(inputs)) {
  if (name === SAME_INSTANCE && phase === "replay") continue;
  const f = fixture(name);
  if (phase === "startup") {
    await f.emit("session_start", { reason: "startup" });
    const ready = JSON.parse(fs.readFileSync(join(f.dir, "pi-startup-ready.json"), "utf8"));
    assert.equal(ready.schema, 2);
    assert.equal(ready.claim_token, f.record.token);
  } else if (phase === "run") {
    // The real core claim and the real core cancel intent are in place; no request record
    // exists, and the old extension never looks for one.
    assert.equal(fs.existsSync(join(f.dir, "pi-cancel-request.json")), false);
    await f.emit("before_agent_start", { prompt: f.record.prompt });
    await f.emit("agent_start");
    f.tick(); f.tick();
    assert.deepEqual(f.counts(), [1, 1], "the old extension aborts once on the core intent");
    assert.equal(JSON.parse(fs.readFileSync(join(f.dir, ACCEPTED), "utf8")).claim_token, f.record.token);
    await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "aborted", content: [] }] });
    assert.equal(f.timers.size, 0);
    await f.emit("agent_settled");
    assert.equal(f.payloads.length, 1);
    assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.record.token);
    if (name === SAME_INSTANCE) {
      // A release in a session of this extension removes the core claim and nothing else.
      fs.rmSync(join(f.dir, "turn.claim"));
      assert.equal(fs.existsSync(join(f.dir, "pi-pending-turn.json")), true);
      await f.emit("before_agent_start", { prompt: f.record.prompt });
      await f.emit("agent_start");
      assert.equal(f.timers.size, 0, "no cancel watch for a replayed settled marker");
      f.tick();
      assert.deepEqual(f.counts(), [1, 1], "a replayed settled marker must not abort again");
      await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop",
        content: [{ type: "text", text: f.record.response }] }] });
      await f.emit("agent_settled");
      assert.equal(f.payloads.length, 1, "a replayed settled marker must not report a result");
    }
  } else {
    assert.equal(phase, "replay");
    // The settled Claim is released: the old extension reads no core claim, so the replayed
    // marker is not correlated, whatever core cancel intent remains.
    await f.emit("before_agent_start", { prompt: f.record.prompt });
    await f.emit("agent_start");
    f.tick();
    // No abort and no new acceptance. The acceptance of the settled turn is still there, as
    // it was with 0.4.51: a session of this extension keeps that lifecycle, and the record
    // names a Claim that is gone.
    assert.deepEqual(f.counts(), [0, 0], "a replayed settled marker must not abort");
    assert.equal(JSON.parse(fs.readFileSync(join(f.dir, ACCEPTED), "utf8")).claim_token, f.record.token);
    await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop",
      content: [{ type: "text", text: f.record.response }] }] });
    await f.emit("agent_settled");
    assert.equal(f.payloads.length, 0, "a replayed settled marker must not report a result");
  }
}
fs.writeFileSync(join(directory, `payloads-${phase}.json`), JSON.stringify(fixtures));
