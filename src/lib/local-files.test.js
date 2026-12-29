import { expect, test } from "bun:test";
import { localReference, matchLocalFiles } from "./local-files.js";

const tags = { title:"Ä + B", artist:"Artist", album:"Vol. 1" };
const file = { tags:{...tags, title:"Edited"}, original:tags, track:{duration_ms:161900} };
const uri = "spotify:local:ARTIST:Vol.+1:%C3%84%20%2B+B:161";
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
