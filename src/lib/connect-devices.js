// A cloud refresh must keep LAN receivers available, but not a vanished
// cloud device. When a receiver comes online, Spotify's capabilities win.
export function mergeConnectDevices(result, previous = null) {
  const lan = previous?.lan ?? result.devices.filter((device) => result.lan_ids.includes(device.id));
  const devices = previous && lan.length
    ? result.devices.concat(lan.filter((receiver) => !result.devices.some((device) => device.id === receiver.id)))
    : result.devices;
  return { devices, lan, discoveryError: previous?.discoveryError ?? result.discovery_error };
}

// null means this computer, undefined means Spotify reported no active device.
// Keep the row itself so a restricted or ID-less active device is still visible.
export function reportedOutput(result, playingBuiltIn) {
  return playingBuiltIn || result.this_computer_active ? null : result.devices.find((device) => device.is_active);
}

/* Spotify names a device's kind in CamelCase ("CastVideo", "GameConsole");
   folded to letters, each maps to a glyph and a word a person would use. */
const DEVICE_KINDS = {
  computer: ["computer", "Computer"],
  smartphone: ["phone", "Phone"],
  tablet: ["tablet", "Tablet"],
  speaker: ["speaker", "Speaker"],
  avr: ["speaker", "Receiver"],
  audiodongle: ["cast", "Audio dongle"],
  castaudio: ["cast", "Cast"],
  castvideo: ["cast", "Cast"],
  tv: ["tv", "TV"],
  stb: ["tv", "Set-top box"],
  gameconsole: ["tv", "Console"],
  automobile: ["speaker", "Car"],
};

export function deviceKind(type) {
  return DEVICE_KINDS[String(type ?? "").toLowerCase().replace(/[^a-z]/g, "")] ?? ["speaker", ""];
}

export function connectStatus(reported, playback) {
  const target = playback.output_device_id || null;
  const active = reported === undefined ? target : reported?.id || reported;
  const play = `Play on ${target ? playback.output_device_name : "this computer"}`;
  const here = `Active on ${reported?.name ?? "this computer"}`;
  const title = reported === undefined ? play : active === target ? here : `${here} · ${play}`;
  return { active, target, title };
}

// Describes active or targeted playback on another Spotify device for the player bar.
export function remotePlaybackInfo(reported, playback) {
  const target = playback.output_device_id || null;
  if (reported && typeof reported === "object") {
    const controlled = target !== null && reported.id === target;
    const name = reported.name || playback.output_device_name || "another device";
    const [glyph] = deviceKind(reported.type);
    const label = controlled
      ? `${playback.playing ? "Playing on" : "Paused on"} ${name}`
      : `Active on ${name}`;
    return { name, glyph, controlled, label };
  }
  if (reported === undefined && target) {
    const name = playback.output_device_name || "another device";
    return {
      name,
      glyph: "devices",
      controlled: true,
      label: `${playback.playing ? "Playing on" : "Paused on"} ${name}`,
    };
  }
  return null;
}
