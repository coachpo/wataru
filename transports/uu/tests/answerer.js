// Independent libwebrtc answerer: neither the Rust SDP generator nor its wire codec.
"use strict";

// This fixture uses only varints and short length-delimited fields.
const json = value => new TextEncoder().encode(JSON.stringify(value));
const parse = value => JSON.parse(new TextDecoder().decode(value));
function check(ok) {
  if (!ok) throw Error("unexpected mapping protocol");
}
function integer(n) {
  return n < 128 ? [n] : [(n % 128) + 128, ...integer(Math.floor(n / 128))];
}
const number = (field, n) => [...integer(field * 8), ...integer(n)];
const bytes = (field, data) => [...integer(field * 8 + 2), ...integer(data.length), ...data];
function fields(data) {
  let pos = 0;
  function read() {
    let value = 0, scale = 1;
    for (;;) {
      check(pos < data.length);
      const octet = data[pos++];
      value += (octet % 128) * scale;
      if (octet < 128) return value;
      scale *= 128;
    }
  }
  const result = {};
  while (pos < data.length) {
    const tag = read(), id = Math.floor(tag / 8);
    check(id > 0 && !(id in result));
    if (tag % 8 === 0) result[id] = read();
    else {
      check(tag % 8 === 2);
      const size = read();
      check(pos + size <= data.length);
      result[id] = data.slice(pos, pos + size);
      pos += size;
    }
  }
  return result;
}

async function post(path, body = "") {
  const response = await fetch(path, {method: "POST", body});
  check(response.ok);
  return response;
}

async function exercise() {
  const {offer, stun, forged, port, refused} = await (await fetch("/offer")).json();
  const pc = new RTCPeerConnection({iceServers: [{urls: "stun:" + stun}]});
  const channels = new Map();
  const echo = Promise.withResolvers();
  let valid = true, greeted = false, echoed = false, step = 0, seq = 0;
  const send = (dc, field, value) => {
    const serial = ++seq;
    dc.send(new Uint8Array([...number(1, serial), ...number(2, 100), ...bytes(field, value)]));
    return serial;
  };
  const checked = fn => event => Promise.resolve().then(() => fn(event)).catch(() => {
    valid = false;
    pc.close();
  });

  pc.ondatachannel = ({channel}) => {
    const {id, label} = channel;
    valid &&= id % 2 === 1 && !channels.has(label) && channel.ordered &&
      channel.maxRetransmits === null && channel.maxPacketLifeTime === null;
    channels.set(label, id);
    if (forged) return;
    channel.binaryType = "arraybuffer";
    if (label === "CONTROL_DATA_CHANNEL") {
      let probe;
      const greet = () => {
        // A valid envelope without a tool status is not an initialization.
        channel.send(new Uint8Array(number(1, ++seq)));
        send(channel, 8, bytes(3, new TextEncoder().encode("Fixture")));
        send(channel, 13, [...bytes(1, [1, 2]), ...bytes(3, []),
          ...bytes(4, [...number(8, 2), ...number(9, 2), ...number(10, 2)])]);
        const rect = [...number(3, 1920), ...number(4, 1080), ...number(5, 1920), ...number(6, 1080)];
        send(channel, 7, bytes(1, [...number(2, 60), ...bytes(3, rect), ...bytes(4, rect),
          ...bytes(6, rect), ...number(7, 1), 65, 0, 0, 0, 0, 0, 0, 240, 63]));
        greeted = true;
        probe = send(channel, 3, []);
      };
      channel.onmessage = checked(({data}) => {
        const msg = fields(new Uint8Array(data));
        const action = fields(msg[3]);
        if (!action[1]) {
          send(channel, 3, [...number(1, 1), ...bytes(2, json({seq: msg[1]})), ...bytes(4, [])]);
        } else {
          check(!echoed && action[1] === 1 && parse(action[2]).seq === probe && action[4].length === 0);
          echoed = true;
          echo.resolve();
        }
      });
      if (channel.readyState === "open") greet();
      else channel.onopen = greet;
    } else if (label === "FILE_DATA_CHANNEL") {
      channel.onmessage = checked(async ({data}) => {
        const frame = fields(fields(new Uint8Array(data))[27]);
        const stream = [3, 4, 5, 5, 5][step];
        check(stream && frame[1] === 1 && frame[2] === 2 && frame[3] === stream);
        const reply = (kind, payload = []) => send(channel, 27, [...number(1, 1), ...number(2, 2),
          ...number(3, stream), ...number(4, kind), ...bytes(5, payload)]);
        if (step < 3) {
          check((frame[4] ?? 0) === 0);
          const syn = parse(frame[5]);
          check(syn.version === 1 && syn.target_host === "127.0.0.1");
          check(syn.target_port === (step === 0 ? refused : port));
          // The SYN may arrive before Echo. It must not make us skip the
          // initialization handshake, nor be replayed after the reply.
          await echo.promise;
          if (step === 0) {
            await post("/refused");
            send(channel, 21, []); // Unrelated FILE operation.
            reply(99); // Unknown mapping type.
            reply(4); // DATA_ACK does not open the flow.
            reply(3, json({version: 1, ok: false, error: "refused"}));
          } else if (step === 1) {
            reply(3, [123]); // Truncated JSON ACK.
          } else {
            await post("/open");
            reply(3, json({version: 1, ok: true}));
          }
        } else if (step === 3) {
          check(frame[4] === 2);
          const response = await post("/data", frame[5]);
          reply(2, new Uint8Array(await response.arrayBuffer()));
        } else {
          check(frame[4] === 1);
          await post("/fin");
          reply(1);
        }
        step++;
      });
    }
  };
  await pc.setRemoteDescription(offer);
  const gathered = Promise.withResolvers();
  pc.onicecandidate = ({candidate}) => { if (!candidate) gathered.resolve(); };
  await pc.setLocalDescription(await pc.createAnswer());
  await gathered.promise;
  const {sdp} = pc.localDescription;
  if (!/^a=setup:active$/m.test(sdp) || !/^a=candidate:/m.test(sdp)) throw Error();
  const answer = forged ? sdp.replace(/^a=fingerprint:sha-256 .+$/m,
    "a=fingerprint:sha-256 " + Array(32).fill("00").join(":")) : sdp;
  if (forged && answer === sdp) throw Error();
  // The fixture exits only after checking the reply or the DTLS rejection.
  const response = await fetch("/answer", {method: "POST", body: JSON.stringify(answer)});
  pc.close();
  if (!response.ok) throw Error();
  if (forged) return channels.size === 0;
  return valid && greeted && echoed && step === 5 && channels.size === 2 &&
    channels.has("CONTROL_DATA_CHANNEL") && channels.has("FILE_DATA_CHANNEL");
}

exercise().catch(() => false).then(ok => fetch("/result", {method: "POST", body: String(ok)}));
