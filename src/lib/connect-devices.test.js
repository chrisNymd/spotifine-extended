import { expect, test } from "bun:test";
import { connectStatus, deviceKind, mergeConnectDevices, remotePlaybackInfo, reportedOutput } from "./connect-devices.js";

const local = { output_device_id: "", output_device_name: "" };
const phone = { id: "phone", name: "Phone", is_active: true };
const speaker = { id: "speaker", name: "Speaker", is_active: false };
const selectedSpeaker = { output_device_id: speaker.id, output_device_name: speaker.name };
const cloud = { devices: [phone], this_computer_active: false, lan_ids: [] };

test("a paused phone is active without changing the local Play target", () => {
  const active = reportedOutput(cloud, false);
  expect(connectStatus(active, local)).toEqual({
    active: "phone", target: null, title: "Active on Phone · Play on this computer",
  });
  expect(connectStatus(active, selectedSpeaker)).toEqual({
    active: "phone", target: "speaker", title: "Active on Phone · Play on Speaker",
  });
});

test("active Soloist and audible Built-in take precedence over a stale phone", () => {
  expect(reportedOutput(cloud, true)).toBeNull();
  const output = reportedOutput({ ...cloud, this_computer_active: true }, false);
  expect(connectStatus(output, selectedSpeaker)).toEqual({
    active: null, target: "speaker", title: "Active on this computer · Play on Speaker",
  });
});

test("no active device falls back to the chosen output without claiming it is playing", () => {
  const output = reportedOutput({ ...cloud, devices: [speaker] }, false);
  expect(connectStatus(output, local)).toEqual({ active: null, target: null, title: "Play on this computer" });
  expect(connectStatus(output, selectedSpeaker)).toEqual({
    active: "speaker", target: "speaker", title: "Play on Speaker",
  });
});

test("restricted devices without IDs keep a distinct active row even with duplicate names", () => {
  const restricted = { ...phone, id: null, is_restricted: true };
  const output = reportedOutput({ ...cloud, devices: [{ ...restricted, is_active: false }, restricted] }, false);
  expect(connectStatus(output, local).active).toBe(restricted);
});

test("cloud refresh keeps LAN receivers, prefers cloud capabilities and removes stale rows", () => {
  const full = mergeConnectDevices({ devices: [phone, speaker], lan_ids: [speaker.id] });
  const online = { ...speaker, is_active: true, is_restricted: true };
  const refresh = mergeConnectDevices({ ...cloud, devices: [online] }, full);
  expect(refresh.devices).toEqual([online]);
  expect(mergeConnectDevices(cloud, refresh).devices).toEqual([phone, speaker]);
  expect(mergeConnectDevices(cloud).devices).toEqual([phone]);
});

test("remotePlaybackInfo clearly distinguishes local, controlled remote, and active other devices", () => {
  expect(deviceKind("CastVideo")).toEqual(["cast", "Cast"]);
  expect(deviceKind("UnknownThing")).toEqual(["speaker", ""]);

  expect(remotePlaybackInfo(null, { ...local, playing: true })).toBeNull();
  expect(remotePlaybackInfo(undefined, { ...local, playing: false })).toBeNull();

  expect(remotePlaybackInfo({ ...phone, type: "Smartphone" }, { output_device_id: "phone", output_device_name: "Phone", playing: true })).toEqual({
    name: "Phone", glyph: "phone", controlled: true, label: "Playing on Phone",
  });
  expect(remotePlaybackInfo({ ...phone, type: "Smartphone" }, { output_device_id: "phone", output_device_name: "Phone", playing: false })).toEqual({
    name: "Phone", glyph: "phone", controlled: true, label: "Paused on Phone",
  });
  expect(remotePlaybackInfo({ ...phone, type: "Smartphone" }, { ...local, playing: false })).toEqual({
    name: "Phone", glyph: "phone", controlled: false, label: "Active on Phone",
  });
  expect(remotePlaybackInfo(undefined, { ...selectedSpeaker, playing: true })).toEqual({
    name: "Speaker", glyph: "devices", controlled: true, label: "Playing on Speaker",
  });
});
