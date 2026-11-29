// Guard the preserved agent rendering baseline. This is not a visual screenshot test.
// Changes to these files must be reviewed against the owner's preservation rule.
// A non-visual change may update the baseline only with explicit evidence that
// the agent interface is preserved; visual changes require owner authorization.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";

const baseline = {
  "body.js": "93c4db11d741e5ef6a7723ebf2f65d8231ed603e",
  "pixel-dashboard.css": "36aca44abd1258b4a1fb80ef99fbbcec6e0d24c3",
  "office-motion.js": "eda2b8e4255b2b26c790e2c3b1f3f24e50d890a6",
  "office-v2.css": "1572d11f21ea8aeb229d8f917a6f25d6b6d76798",
  "office-v2.js": "3a7c07eb4fba01b584a97979647e1b270751559d",
  "o.js": "f75781ad3617254e590c4a279164ec5efaa3db67"
};

function gitBlobHash(source) {
  // Git for Windows may check out text files using CRLF.
  const bytes = Buffer.from(source.replace(/\r\n/g, "\n"), "utf8");
  return createHash("sha1")
    .update("blob " + bytes.length + "\0")
    .update(bytes)
    .digest("hex");
}

test("Git blob fingerprint is independent of checkout line endings", () => {
  assert.equal(gitBlobHash("hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
  assert.equal(gitBlobHash("hello\r\n"), gitBlobHash("hello\n"));
  assert.notEqual(gitBlobHash("hello\n"), gitBlobHash("changed\n"));
});

for (const [file, expected] of Object.entries(baseline)) {
  test("preserved agent renderer baseline: " + file, () => {
    const source = readFileSync(new URL("../ui/" + file, import.meta.url), "utf8");
    assert.equal(gitBlobHash(source), expected,
      "Renderer baseline changed; review the agent interface preservation requirement before updating.");
  });
}
