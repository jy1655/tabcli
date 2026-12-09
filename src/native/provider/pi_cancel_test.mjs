// Executes the installed extension with real record I/O and deterministic lifecycle/timers.
// The extension reads only the Pi adapter's records: its Claim is the pending turn record
// and its cancel intent is the forwarded request record. Every record staged here is the
// real bytes a Rust writer produced, except the deliberately malformed cases.
import assert from "node:assert/strict";
import * as fs from "node:fs";
import { join } from "node:path";
import vm from "node:vm";

const directory = process.argv[2];
const phase = process.argv[3] ?? "main";
const source = fs.readFileSync(join(directory, "extension.js"), "utf8")
  .replace(/^import .*;\n/gm, "")
  .replace("export default function (pi)", "function install(pi)");

const inputs = JSON.parse(fs.readFileSync(join(directory, "inputs.json"), "utf8"));
const fixtures = [];
const PENDING = "pi-pending-turn.json";
const REQUEST = "pi-cancel-request.json";
const ACCEPTED = "pi-cancel-accepted.json";

async function fixture(name) {
  const dir = join(directory, name);
  const records = inputs[name];
  const first = records[0].token;
  const second = records[1]?.token;
  const record = (token) => records.find((r) => r.token === token);
  const handlers = new Map();
  const timers = new Map();
  const payloads = [];
  let nextTimer = 0;
  let aborts = 0;
  let acceptedWrites = 0;
  let failAccepted = false;
  let throwAbort = false;
  // TAB installs the pending turn of a Claim; that record is the extension's Claim.
  const claim = (token) => fs.writeFileSync(join(dir, PENDING), record(token).pending);
  // TAB forwards a recorded cancel intent as the request record.
  const cancel = (token) => fs.writeFileSync(join(dir, REQUEST), record(token).cancel);
  const context = vm.createContext({
    process: { env: { AGENT_BRIDGE_NATIVE_SESSION_DIR: dir, AGENT_BRIDGE_EXECUTABLE: "fake" }, pid: 1 },
    join, Buffer, TextDecoder, unlinkSync: fs.unlinkSync,
    lstatSync: fs.lstatSync, openSync: fs.openSync, fstatSync: fs.fstatSync,
    readSync: fs.readSync, closeSync: fs.closeSync,
    writeFileSync: fs.writeFileSync,
    renameSync(from, to) {
      if (to.endsWith(ACCEPTED)) {
        if (failAccepted) throw new Error("accepted write failed");
        acceptedWrites += 1;
      }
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
  context.install({ on(name, callback) { handlers.set(name, callback); } });
  assert.equal(timers.size, 0, "factory must not start timers");
  const ctx = {
    abort() { aborts += 1; if (throwAbort) throw new Error("stale ctx"); },
    sessionManager: { getSessionId: () => `pi-${name}`, getLeafId: () => `leaf-${name}` },
    ui: { notify() {} },
  };
  const emit = async (name, event = {}) => handlers.get(name)?.(event, ctx);
  const start = async (token, correlated = true) => {
    claim(token);
    await emit("before_agent_start", { prompt: correlated ? record(token).prompt : "manual" });
    await emit("agent_start");
  };
  const tick = () => { for (const callback of [...timers.values()]) callback(); };
  const end = async (reason = "aborted", text = "result") => {
    await emit("agent_end", { messages: [{ role: "assistant", stopReason: reason, content: [{ type: "text", text }] }] });
    assert.equal(timers.size, 0, "agent_end clears timer");
    await emit("agent_settled");
  };
  const exists = (file) => fs.existsSync(join(dir, file));
  fixtures.push({ name, payloads });
  return { dir, first, second, records, claim, cancel, emit, start, tick, end, timers, payloads, exists,
    counts: () => [aborts, acceptedWrites],
    failAccepted: () => { failAccepted = true; },
    throwAbort: () => { throwAbort = true; },
  };
}

// A record's real bytes with a 0xff byte inside an extra string field: still the same JSON
// object to a lossy decoder, but not UTF-8.
function invalidUtf8(text) {
  const end = text.lastIndexOf("}");
  return Buffer.concat([
    Buffer.from(`${text.slice(0, end)},"extra":"`), Buffer.from([0xff]), Buffer.from(`"${text.slice(end)}`),
  ]);
}

if (phase === "startup") {
  for (const name of Object.keys(inputs)) {
    const f = await fixture(name);
    await f.emit("session_start", { reason: "startup" });
  }
} else if (phase === "settle") {
  // A correlated turn settles normally while a real forwarded cancel for it is present but
  // not yet read: no tick runs before the stop result.
  const f = await fixture("settled_marker_replay");
  await f.start(f.first);
  f.cancel(f.first);
  await f.end("stop", f.records[0].response);
  assert.deepEqual(f.counts(), [0, 0]);
  assert.equal(f.exists(ACCEPTED), false);
  assert.equal(f.payloads.length, 1);
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
} else if (phase === "replay") {
  // After Rust settled the turn, the exact marked prompt of that settled Claim is replayed
  // into the same session directory. Nothing is staged: retirement left no Claim.
  const f = await fixture("settled_marker_replay");
  await f.emit("before_agent_start", { prompt: f.records[0].prompt });
  await f.emit("agent_start");
  f.tick();
  assert.deepEqual(f.counts(), [0, 0], "a replayed settled marker must not abort");
  assert.equal(f.exists(ACCEPTED), false, "a replayed settled marker must not accept a cancel");
  await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop",
    content: [{ type: "text", text: f.records[0].response }] }] });
  await f.emit("agent_settled");
  assert.equal(f.payloads.length, 0, "a replayed settled marker must not report a result");
} else if (phase === "unforwarded") {
  // The core intent is recorded but its forwarded copy is missing (a stop between the two
  // writes): the extension reads no core record, so the intent alone aborts nothing.
  const f = await fixture("intent_without_forward");
  assert.equal(fs.existsSync(join(f.dir, "cancel.json")), true);
  assert.equal(f.exists(REQUEST), false);
  await f.start(f.first);
  f.tick(); f.tick();
  assert.deepEqual(f.counts(), [0, 0], "the core cancel record alone must not abort");
  assert.equal(f.exists(ACCEPTED), false);
} else if (phase === "forwarded") {
  // The repeated `cancel` forwarded the recorded intent: the request is in place as Rust
  // wrote it, and the same run now aborts exactly once.
  const f = await fixture("intent_without_forward");
  assert.equal(f.exists(REQUEST), true);
  await f.start(f.first);
  f.tick(); f.tick();
  assert.deepEqual(f.counts(), [1, 1]);
  assert.equal(JSON.parse(fs.readFileSync(join(f.dir, ACCEPTED))).claim_token, f.first);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.first);
} else {
assert.equal(phase, "main");
{
  const f = await fixture("matched_duplicate");
  f.claim(f.first);
  await f.emit("session_start", { reason: "startup" });
  await f.start(f.first);
  // No request yet: the watch keeps running, and the same timer acts once one appears.
  f.tick();
  assert.deepEqual(f.counts(), [0, 0]);
  assert.equal(f.timers.size, 1);
  f.cancel(f.first); f.tick();
  f.cancel(f.first); f.tick();
  assert.deepEqual(f.counts(), [1, 1]);
  assert.equal(JSON.parse(fs.readFileSync(join(f.dir, "pi-startup-ready.json"))).schema, 3);
  assert.equal(JSON.parse(fs.readFileSync(join(f.dir, ACCEPTED))).claim_token, f.first);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.first);
}
for (const kind of ["prompt_mismatch", "claim_mismatch", "claim_replaced"]) {
  const f = await fixture(kind);
  await f.start(f.first, kind !== "prompt_mismatch");
  f.cancel(kind === "claim_mismatch" ? f.second : f.first);
  if (kind === "claim_replaced") f.claim(f.second);
  f.tick();
  assert.deepEqual(f.counts(), [0, 0]);
  if (kind === "prompt_mismatch") {
    await f.end();
    assert.equal(f.payloads.length, 0);
  }
}
{
  const f = await fixture("stale_callback");
  await f.start(f.first);
  const oldTick = [...f.timers.values()][0];
  assert.equal(typeof oldTick, "function");
  await f.start(f.second); f.cancel(f.second);
  oldTick();
  assert.deepEqual(f.counts(), [0, 0]);
  f.tick();
  assert.deepEqual(f.counts(), [1, 1]);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.second);
}
{
  const f = await fixture("direct_escape");
  await f.start(f.first); f.cancel(f.first);
  // Even intent alone does not prove the extension called abort.
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
  assert.match(f.payloads[0].agent_bridge_error, /aborted/);
}
for (const kind of ["write_failure", "abort_failure"]) {
  const f = await fixture(kind);
  await f.start(f.first); f.cancel(f.first);
  if (kind === "write_failure") f.failAccepted(); else f.throwAbort();
  f.tick(); f.tick();
  assert.deepEqual(f.counts(), [1, 0]);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
}
for (const event of ["agent_settled", "session_shutdown"]) {
  const f = await fixture(event);
  await f.start(f.first);
  const oldTick = [...f.timers.values()][0];
  assert.equal(typeof oldTick, "function");
  await f.emit(event); await f.emit(event);
  assert.equal(f.timers.size, 0);
  f.cancel(f.first); oldTick();
  assert.deepEqual(f.counts(), [0, 0]);
}
{
  const f = await fixture("normal_completion_wins");
  await f.start(f.first); f.cancel(f.first); f.tick();
  await f.end("stop");
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
  assert.equal(f.payloads[0].last_assistant_message, "result");
  // Preserve the unmarked-result assertion, then exercise a publishable retry.
  await f.start(f.first); f.tick();
  await f.end("stop", f.records[0].response);
  assert.deepEqual(f.counts(), [1, 1]);
}
{
  const f = await fixture("two_claims_and_retry");
  for (const token of [f.first, f.second]) {
    await f.start(token); f.cancel(token); f.tick();
    await f.end();
    assert.equal(f.payloads.at(-1).agent_bridge_cancel_claim_token, token);
    // An automatic retry with the same claim must not call abort again.
    await f.start(token); f.tick();
    await f.end("error");
    assert.equal(f.payloads.at(-1).agent_bridge_cancel_claim_token, undefined);
  }
  assert.deepEqual(f.counts(), [2, 2]);
}
{
  const f = await fixture("settlement_without_aborted_end");
  await f.start(f.first);
  await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "error" }] });
  f.cancel(f.first); f.tick();
  await f.emit("agent_settled");
  assert.deepEqual(f.counts(), [0, 0]);
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
  assert.match(f.payloads[0].agent_bridge_error, /error/);
}

{
  const f = await fixture("retry_without_before_agent_start");
  await f.start(f.first);
  const oldTick = [...f.timers.values()][0];
  await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "error" }] });
  // Pi can retry the same claim without another before_agent_start event.
  await f.emit("agent_start");
  f.cancel(f.first);
  oldTick();
  assert.deepEqual(f.counts(), [0, 0]);
  f.tick();
  assert.deepEqual(f.counts(), [1, 1]);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.first);
}
{
  const f = await fixture("partial_json_then_valid_record");
  await f.start(f.first);
  fs.writeFileSync(join(f.dir, REQUEST), '{"schema":1,"claim_token":');
  f.tick();
  assert.deepEqual(f.counts(), [0, 0]);
  f.cancel(f.first); f.tick(); f.tick();
  assert.deepEqual(f.counts(), [1, 1]);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.first);
}
for (const [name, accepted, errorMessage, expected] of [
  ["tool_abort_accepted", true, "This operation was aborted", true],
  ["tool_abort_direct_escape", false, "This operation was aborted", undefined],
  ["tool_network_error", true, "Network connection failed", undefined],
  ["tool_abort_message_not_exact", true, "This operation was aborted elsewhere", undefined],
  ["tool_abort_wrong_accepted_claim", "wrong", "This operation was aborted", undefined],
  // An acceptance naming this claim, but not the bytes the extension writes: it did not
  // come from this extension's own abort call, so the outcome is not attributed to TAB.
  ["tool_abort_acceptance_in_another_form", "other form", "This operation was aborted", undefined],
]) {
  const f = await fixture(name);
  await f.start(f.first); f.cancel(f.first);
  if (accepted === true) f.tick();
  if (accepted === "wrong") {
    fs.writeFileSync(join(f.dir, ACCEPTED), JSON.stringify({ schema: 1, claim_token: f.second }));
  }
  if (accepted === "other form") {
    fs.writeFileSync(join(f.dir, ACCEPTED), JSON.stringify({ schema: 1, claim_token: f.first }, null, 2));
  }
  await f.emit("agent_end", { messages: [
    { role: "assistant", stopReason: "toolUse", content: [{ type: "toolCall" }] },
    { role: "toolResult", isError: true },
    { role: "assistant", stopReason: "error", errorMessage, content: [] },
  ] });
  assert.equal(f.timers.size, 0);
  await f.emit("agent_settled");
  assert.equal(f.payloads[0].agent_bridge_error, `Pi turn ended with error: ${errorMessage}`);
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, expected === true ? f.first : expected, name);
}

{
  const f = await fixture("normal_complete");
  await f.start(f.first);
  await f.end("stop", f.records[0].response);
}
// The extension's reads refuse a link at the pending turn or the request: no Claim or no
// cancel is read, so none is accepted.
for (const [name, record] of [["linked_claim", PENDING], ["linked_cancel", REQUEST]]) {
  const f = await fixture(name);
  await f.start(f.first);
  f.cancel(f.first);
  if (process.platform === "win32") continue;
  const path = join(f.dir, record);
  const target = join(f.dir, `${record}.target`);
  fs.renameSync(path, target);
  fs.symlinkSync(target, path);
  f.tick();
  assert.deepEqual(f.counts(), [0, 0], name);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined, name);
}
{
  // A pending turn that is not UTF-8: the real record with a 0xff byte in an extra field.
  const f = await fixture("invalid_claim");
  fs.writeFileSync(join(f.dir, PENDING), invalidUtf8(f.records[0].pending));
  fs.rmSync(join(f.dir, "pi-startup-ready.json"), { force: true });
  await f.emit("session_start", { reason: "startup" });
  // A pending turn that is not UTF-8 reads as no Claim: no startup record is written.
  assert.equal(fs.existsSync(join(f.dir, "pi-startup-ready.json")), false);
}
{
  // A cancel request that is not UTF-8: a 0xff byte inside an extra string field.
  const f = await fixture("invalid_cancel");
  await f.start(f.first);
  fs.writeFileSync(join(f.dir, REQUEST), invalidUtf8(f.records[0].cancel));
  f.tick();
  // A cancel request that is not UTF-8 supplies no intent.
  assert.deepEqual(f.counts(), [0, 0]);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
}
// A pending turn that TAB's own reader rejects grants nothing here either. Each case is the
// real record with one change a plain JSON parser would let through: an input fingerprint
// that is not one, a byte-order mark, the schema written as another number form, and a
// repeated member whose last value is the valid one. Rust reads these same bytes afterwards.
for (const [name, damage] of [
  ["rejected_pending_fingerprint", (text) => JSON.stringify({
    ...JSON.parse(text), windows_input: { sha256: "not-a-digest", utf8_bytes: 1 },
  }, null, 2)],
  ["rejected_pending_bom", (text) => Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from(text)])],
  ["rejected_pending_number_form", (text) => text.replace('"schema": 1,', '"schema": 1.0,')],
  ["rejected_pending_repeated_member", (text) => text.replace("{\n", '{\n  "schema": 2,\n')],
  // Another member whose name is an escaped lone surrogate: JSON to this runtime, an error to
  // TAB's reader even in a member it would otherwise skip.
  ["rejected_pending_surrogate_member", (text) => text.replace("{\n", '{\n  "\\ud800": 0,\n')],
]) {
  const f = await fixture(name);
  const damaged = damage(f.records[0].pending);
  assert.notEqual(damaged.toString(), f.records[0].pending, `${name}: the record was not changed`);
  fs.writeFileSync(join(f.dir, PENDING), damaged);
  await f.emit("before_agent_start", { prompt: f.records[0].prompt });
  await f.emit("agent_start");
  f.cancel(f.first);
  assert.equal(f.timers.size, 0, `${name}: no cancel watch without a Claim`);
  f.tick();
  assert.deepEqual(f.counts(), [0, 0], name);
  await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop",
    content: [{ type: "text", text: f.records[0].response }] }] });
  await f.emit("agent_settled");
  assert.equal(f.payloads.length, 0, `${name}: an invalid pending turn correlates nothing`);
}
{
  // A pending turn with one more member, in TAB's own indentation: TAB's reader skips the
  // member, but TAB never writes it, so the extension takes no Claim from the record.
  const f = await fixture("pending_with_another_member");
  fs.writeFileSync(join(f.dir, PENDING),
    JSON.stringify({ ...JSON.parse(f.records[0].pending), note: "x" }, null, 2));
  await f.emit("before_agent_start", { prompt: f.records[0].prompt });
  await f.emit("agent_start");
  f.cancel(f.first);
  assert.equal(f.timers.size, 0);
  f.tick();
  assert.deepEqual(f.counts(), [0, 0]);
  await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop",
    content: [{ type: "text", text: f.records[0].response }] }] });
  await f.emit("agent_settled");
  assert.equal(f.payloads.length, 0);
}
{
  // The request is an intent only as the exact bytes TAB writes for this Claim. One timer
  // sees the same request without TAB's indentation, with its members in the other order and
  // with one more member, acts on none of them, and then acts on the real bytes.
  const f = await fixture("request_in_another_form");
  await f.start(f.first);
  const request = JSON.parse(f.records[0].cancel);
  for (const other of [
    JSON.stringify(request),
    JSON.stringify({ claim_token: request.claim_token, schema: request.schema }, null, 2),
    JSON.stringify({ ...request, note: "x" }, null, 2),
  ]) {
    assert.notEqual(other, f.records[0].cancel);
    fs.writeFileSync(join(f.dir, REQUEST), other);
    f.tick();
    assert.deepEqual(f.counts(), [0, 0], other);
  }
  f.cancel(f.first); f.tick();
  assert.deepEqual(f.counts(), [1, 1]);
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, f.first);
}
{
  // One extension instance across a settlement: the turn it correlated settles, TAB retires
  // the Claim (the removal below stands in for the Rust retirement that the replay test
  // proves on the real settlement), and the same instance is then given the settled marker
  // again. Nothing it remembers from the settled turn makes the replay current.
  const f = await fixture("replay_into_the_settling_instance");
  await f.start(f.first);
  f.cancel(f.first);
  await f.end("stop", f.records[0].response);
  assert.equal(f.payloads.length, 1);
  for (const file of [REQUEST, ACCEPTED, PENDING]) fs.rmSync(join(f.dir, file), { force: true });
  await f.emit("before_agent_start", { prompt: f.records[0].prompt });
  await f.emit("agent_start");
  assert.equal(f.timers.size, 0, "no cancel watch for a replayed settled marker");
  f.tick();
  assert.deepEqual(f.counts(), [0, 0], "a replayed settled marker must not abort");
  await f.emit("agent_end", { messages: [{ role: "assistant", stopReason: "stop",
    content: [{ type: "text", text: f.records[0].response }] }] });
  await f.emit("agent_settled");
  assert.equal(f.payloads.length, 1, "a replayed settled marker must not report a result");
}
{
  // A Claim released while its run is alive (a monitor failure, close or repair): the run
  // was started and correlated, the real forwarded request is present but not yet read.
  // The harness cannot call Rust mid-run, so it removes exactly the records Rust retirement
  // removes (`turn::retire`, proven on the real release paths by the Rust monitor tests);
  // the removal stands in for that retirement.
  const f = await fixture("claim_retired_mid_run");
  await f.start(f.first);
  f.cancel(f.first);
  assert.equal(f.timers.size, 1);
  for (const file of [REQUEST, ACCEPTED, PENDING]) fs.rmSync(join(f.dir, file), { force: true });
  f.tick(); f.tick();
  assert.deepEqual(f.counts(), [0, 0], "a retired Claim must not abort");
  assert.equal(f.exists(ACCEPTED), false, "a retired Claim must not accept a cancel");
  await f.end();
  assert.equal(f.payloads[0].agent_bridge_cancel_claim_token, undefined);
}
}
fs.writeFileSync(join(directory, `payloads-${phase}.json`), JSON.stringify(fixtures));
