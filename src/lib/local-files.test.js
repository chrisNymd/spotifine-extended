import { expect, test } from "bun:test";
import { localReference, matchLocalFiles, withLocalTracks } from "./local-files.js";
import { installStateStub, installTauriMock, settle } from "./test-tauri-mock.js";

const tags = { title:"Ä + B", artist:"Artist", album:"Vol. 1" };
const file = { tags:{...tags, title:"Edited"}, original:tags, track:{duration_ms:161900} };
const uri = "spotify:local:ARTIST:Vol.+1:%C3%84%20%2B+B:161";
test("playlist reads, queue installs and fresh playlist events use the same local match", async () => {
  installStateStub();
  const state = await import("./state.svelte.js?local-file-playlist");
  const page = {id:"own", tracks:[{uri:"spotify:track:abc"}], local_slots:[[0,uri,45]]};
  const local = { ...file.track, uri: "spotify:local:::" + "a".repeat(64) + ":161" };
  let installed, reads = 0;
  const mock = installTauriMock(async (cmd, args) => {
    if (cmd === "get_state") return { settings: { local_files_enabled: true, playback_backend: "soloist" } };
    if (cmd === "browse_playlist") return page;
    if (cmd === "local_library") {
      expect(args.entriesOnly).toBe(true);
      reads++;
      return { entries: [{...file, track:local}] };
    }
    if (cmd === "play_playlist_row") {
      installed = args.selection.rows;
      return { queue_revision: 10 };
    }
    return null;
  });
  try {
    expect(await state.api.browsePlaylist("own")).toBe(page);
    expect(reads).toBe(0);
    await state.initEvents();
    await settle();
    const result = await state.api.browsePlaylist("own");
    await new state.PlaylistRowQueue(result.tracks, "playlist:own").play(0, { automaticStart:true });
    expect(installed.map(t => t.uri)).toEqual([local.uri, "spotify:track:abc"]);
    Object.assign(state.route, { name:"playlist", id:"own" });
    mock.emit("playlist", { ...page, local_slots:[[1,uri,55]], membership_fresh:true });
    await settle();
    expect(state.detail.playlist.tracks.map(t => t.uri)).toEqual(["spotify:track:abc",local.uri]);
    expect(state.detail.playlist.tracks[1].added_at).toBe(55);
    expect(reads).toBe(2);
  } finally { mock.restore(); }
});
test("playlist playback inserts only uniquely matched imports at their source positions", () => {
  const managed = { ...file, track: { ...file.track, uri: "spotify:local:::" + "a".repeat(64) + ":161" } };
  const page = { tracks: [{uri:"a"}, {uri:"b"}], rows_complete:false, local_slots:[
    [0,uri,1], [1,uri.replace("ARTIST","DJ"),2], [1,uri,3], [1,uri,4], [2,uri,5],
  ] };
  const result = withLocalTracks(page, [managed]);
  const local = managed.track.uri;
  expect(result.tracks.map(t => t.uri)).toEqual([local,"a",local,local,"b",local]);
  expect(result.tracks.map(t => t.added_at)).toEqual([1,undefined,3,4,undefined,5]);
  expect(result.rows_complete).toBe(false);
  expect(page.tracks).toHaveLength(2);
  expect(withLocalTracks(page, [managed, {...managed}])).toBe(page);
  expect(withLocalTracks(page, [])).toBe(page);
});
test("sync deduplicates playlists and matches original or edited tags", () => {
  const result = matchLocalFiles({entries:[file], references:[[uri,"1","One"],[uri,"1","One"],["spotify:local:artist:Vol.+1:edited:162","2","Two"]]});
  expect(result.files[0].lists).toEqual(["One","Two"]);
  expect(result.missing).toEqual([]);
});
test("different recordings, title-only, invalid and ambiguous references stay unlinked", () => {
  expect(localReference("spotify:local:a:b:%zz:1")).toBeNull();
  const result = matchLocalFiles({entries:[file, file], references:[[uri,"1","One"],[uri,"2","Two"],
    [uri.replace("161","164"),"1","One"], [uri.replace("ARTIST","DJ"),"1","One"],["spotify:track:abc","1","One"]]});
  expect(result.files[0].lists).toEqual([]);
  expect(result.missing).toHaveLength(3);
  expect(result.missing.find(x=>x.ambiguous).lists).toHaveLength(2);
  expect(matchLocalFiles({entries:[{tags:{title:"Title"},track:file.track}],references:[["spotify:local:::Title:162","1","One"]]}).missing).toHaveLength(1);
});
