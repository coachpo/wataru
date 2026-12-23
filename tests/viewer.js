// An independent libwebrtc endpoint for the offline acceptance lab. No
// access to a real account, production signaling, or the Rust wire codec.
"use strict";
const params = new URLSearchParams(location.search);
const encode = value => new TextEncoder().encode(JSON.stringify(value));
const decode = value => JSON.parse(new TextDecoder().decode(value));
const assert = (ok, message) => { if (!ok) throw Error(message); };
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));

function varint(value) {
  const result = [];
  while (value >= 128) {
    result.push((value % 128) + 128);
    value = Math.floor(value / 128);
  }
  return [...result, value];
}

const integer = (field, n) => [...varint(field * 8), ...varint(n)];
function bytes(field, data) {
  const head = [...varint(field * 8 + 2), ...varint(data.length)];
  const out = new Uint8Array(head.length + data.length);
  out.set(head);
  out.set(data, head.length);
  return out;
}

function fields(data) {
  let pos = 0;
  function number() {
    let n = 0, scale = 1;
    for (;;) {
      assert(pos < data.length, "short varint");
      const b = data[pos++];
      n += (b & 127) * scale;
      if (b < 128) return n;
      scale *= 128;
    }
  }
  const result = {};
  while (pos < data.length) {
    const key = number(), id = Math.floor(key / 8);
    if (key % 8 === 0) result[id] = number();
    else if (key % 8 === 2) {
      const n = number();
      result[id] = data.subarray(pos, pos + n);
      pos += n;
    } else throw Error("unexpected wire type");
    assert(pos <= data.length, "truncated message");
  }
  return result;
}

function concat(a, b) {
  const buf = new Uint8Array(a.length + b.length);
  buf.set(a);
  buf.set(b, a.length);
  return buf;
}

function mapping(rule, type, data = []) {
  // Default SYN (0) omitted. Identical stream ID across distinct rules.
  const key = [...integer(1, 21), ...integer(2, rule), ...integer(3, 1)];
  if (type) key.push(...integer(4, type));
  const body = concat(key, bytes(5, data));
  return concat([...integer(1, rule + 70), ...integer(2, 100)], bytes(27, body));
}

async function until(test, name, limit = 12000) {
  const start = performance.now();
  while (!await test()) {
    if (performance.now() - start > limit) throw Error("timeout: " + name);
    await pause(10);
  }
}

async function exercise(fail) {
  const pc = new RTCPeerConnection({iceServers: [{urls: "stun:" + params.get("stun")}]});
  const bad = params.has("bad");
  if (params.has("media")) {
    pc.addTransceiver("audio", {direction: "recvonly"});
    pc.addTransceiver("video", {direction: "recvonly"});
  }
  const ws = new WebSocket(params.get("ws"));
  const channels = {};
  const signals = new Set();
  const streams = new Map();
  const checked = f => (...args) => Promise.resolve().then(() => f(...args)).catch(fail);
  for (const label of ["CONTROL", "TEXT", "STREAMER", "FILE", "BINARY"]) {
    const dc = pc.createDataChannel(label + "_DATA_CHANNEL");
    dc.binaryType = "arraybuffer";
    channels[label] = dc;
    dc.onmessage = checked(({data}) => {
      const msg = fields(new Uint8Array(data));
      if (label === "CONTROL") {
        if (msg[3]) {
          const echo = fields(msg[3]);
          assert(echo[1] === 1 && decode(echo[2]).seq === 417, "echo correlation");
          assert(echo[4].length === 0, "unexpected tool capabilities");
          signals.add("echo");
        } else if (msg[7]) {
          assert(fields(msg[7])[1].length > 0, "empty screen inventory");
          signals.add("sources");
        } else if (msg[8]) signals.add("selection");
        else if (msg[13]) {
          assert(fields(fields(msg[13])[4])[8] === 2, "tool permission");
          signals.add("metrics");
        } else throw Error("unexpected control message");
      } else if (label === "TEXT") {
        assert(msg[13], "unexpected TEXT operation");
        signals.add("text");
      } else {
        assert(label === "FILE" && msg[27], "unexpected RPC");
        const frame = fields(msg[27]), rule = frame[2], stream = streams.get(rule);
        assert(stream && frame[1] === 21 && frame[3] === 1, "wrong stream key");
        if (frame[4] === 3) {
          const ack = decode(frame[5]);
          assert(stream.ack === undefined && ack.version === 1, "invalid SYN_ACK");
          stream.ack = ack.ok;
          return;
        }
        assert(stream.ack === true, "DATA before SYN_ACK");
        if (frame[4] === 1) { stream.closed = true; return; }
        assert(frame[4] === 2 && !stream.closed, "unexpected stream state");
        for (const byte of frame[5]) {
          assert(byte === ((rule + stream.received) % 251), "payload mismatch");
          stream.received++;
        }
      }
    });
  }

  channels.CONTROL.onopen = () => {
    channels.CONTROL.send(concat(integer(1, 417), bytes(3, [])));
    channels.CONTROL.send(bytes(3, integer(1, 4))); // No desktop upgrade.
  };
  const answered = Promise.withResolvers();
  let description;
  ws.onmessage = checked(async ({data}) => {
    const m = JSON.parse(data);
    if (m.type === "answer") {
      assert(!description, "duplicate answer");
      if (params.has("media")) {
        assert(m.sdp.includes("m=video 0 ") && m.sdp.includes("m=audio 9 ") &&
               m.sdp.includes("a=group:BUNDLE 0 2") &&
               m.sdp.split("m=video")[0].includes("a=inactive"), "incorrect inactive transport anchor");
      }
      description = pc.setRemoteDescription({sdp: m.sdp, type: m.type});
      await description;
      assert(pc.getTransceivers().every(t => !t.currentDirection || ["inactive","stopped"].includes(t.currentDirection)), "media became active");
      answered.resolve();
    } else {
      assert(m.type === "candidate" && description, "misordered answer");
      const index = 0;
      assert(m.candidate.sdpMid === String(index) && m.candidate.sdpMLineIndex === index, "wrong candidate MID");
      await description;
      await pc.addIceCandidate(m.candidate);
    }
  });
  await until(() => ws.readyState === WebSocket.OPEN, "WSS adapter");
  const candidates = [];
  pc.onicecandidate = ({candidate}) => {
    if (candidate) candidates.push(candidate.toJSON());
  };
  await pc.setLocalDescription(await pc.createOffer());
  await until(() => pc.iceGatheringState === "complete", "ICE gathering");
  assert(candidates.length, "no local candidates");
  // Exercise early trickle before offer, plus SDP-only candidates in other runs.
  let sdp = pc.localDescription.sdp;
  if (params.has("trickle")) {
    sdp = sdp.replace(/^a=(?:candidate:.*|end-of-candidates)\r\n/gm, "");
    for (const candidate of candidates) ws.send(JSON.stringify({type: "candidate", candidate}));
    ws.send(JSON.stringify({type: "candidate", candidate: null}));
  }
  if (bad) sdp = sdp.replace(/a=fingerprint:sha-256 .+/g, "a=fingerprint:sha-256 " + Array(32).fill("00").join(":"));
  ws.send(JSON.stringify({type: "offer", sdp}));
  await answered.promise;
  if (bad) {
    await until(() => pc.connectionState === "failed" || ws.readyState === WebSocket.CLOSED, "DTLS rejection");
    assert(signals.size === 0 && channels.FILE.readyState !== "open", "accepted wrong certificate");
    return {rejected: true};
  }
  await until(() => signals.size === 5 && channels.FILE.readyState === "open", "initialization and Echo");
  const file = channels.FILE;
  const syn = (host, port) => encode({version: 1, target_host: host, target_port: port});
  // Wrong channel and unrelated RPCs on FILE must not start a TCP connection.
  channels.TEXT.send(mapping(91, 0, syn("127.0.0.1", +params.get("port"))));
  file.send(bytes(21, []));
  const open = async (rule, port, ok) => {
    const s = {received: 0};
    streams.set(rule, s);
    const lan = rule === 2 && params.has("lan");
    file.send(mapping(rule, 0, syn(lan ? params.get("lan") : "127.0.0.1", lan ? 18081 : port)));
    await until(() => s.ack !== undefined, "SYN_ACK");
    assert(s.ack === ok, "unexpected SYN result");
    return s;
  };
  await open(100, +params.get("refused"), false);
  const count = +params.get("count"), total = +params.get("size");
  const rules = Array.from({length: count}, (_, i) => i + 1);
  await Promise.all(rules.map(rule => open(rule, +params.get("port"), true)));
  for (let offset = 0; offset < total; offset += 128 * 1024) {
    for (const rule of rules) {
      await until(() => file.bufferedAmount < 1024 * 1024, "send window");
      const block = new Uint8Array(Math.min(total - offset, 128 * 1024));
      for (let j = 0; j < block.length; j++) block[j] = (rule + offset + j) % 251;
      file.send(mapping(rule, 2, block));
    }
  }
  await until(() => rules.every(rule => streams.get(rule).received === total), "echo data", 60000);
  for (const rule of rules) {
    file.send(mapping(rule, 4));
    file.send(mapping(rule, 1));
  }
  await until(() => file.bufferedAmount === 0, "FIN drain");
  await until(async () => (await fetch("/drained")).json(), "host drain");
  ws.send(JSON.stringify({type: params.has("expire") ? "expire" : "leave"}));
  await until(() => ws.readyState === WebSocket.CLOSED, "room release");
  return {bytes: count * total, concurrent: count, control: [...signals].sort()};
}

const failure = Promise.withResolvers();
const report = result => fetch("/result", {method:"POST", body:JSON.stringify(result)});
Promise.race([exercise(failure.reject), failure.promise])
  .then(report, e => report({error: e.message}));
