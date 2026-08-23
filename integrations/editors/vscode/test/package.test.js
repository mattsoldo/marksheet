"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

const extensionDirectory = path.resolve(__dirname, "..");
const manifest = JSON.parse(fs.readFileSync(path.join(extensionDirectory, "package.json"), "utf8"));

test("activates automatically only for the Marksheet language", () => {
  assert.ok(manifest.activationEvents.includes("onLanguage:marksheet"));
  assert.equal(manifest.activationEvents.includes("onLanguage:csv"), false);
  assert.equal(manifest.activationEvents.includes("onLanguage:markdown"), false);
  assert.equal(manifest.activationEvents.includes("onLanguage:plaintext"), false);
});

test("ships the repository MIT license with the extension", () => {
  assert.equal(manifest.license, "SEE LICENSE IN LICENSE");
  const license = fs.readFileSync(path.join(extensionDirectory, "LICENSE"), "utf8");
  assert.match(license, /^MIT License$/m);
  assert.match(license, /Copyright \(c\) 2026 Marksheet project contributors/);
});

test("excludes development tests from the VSIX", () => {
  const ignore = fs.readFileSync(path.join(extensionDirectory, ".vscodeignore"), "utf8");
  assert.match(ignore, /^test\/\*\*$/m);
  assert.match(ignore, /^\*\.vsix$/m);
});
