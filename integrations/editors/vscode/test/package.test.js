"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

const extensionDirectory = path.resolve(__dirname, "..");
const manifest = JSON.parse(fs.readFileSync(path.join(extensionDirectory, "package.json"), "utf8"));

test("activates for CSV and Markdown documents", () => {
  assert.ok(manifest.activationEvents.includes("onLanguage:marksheet"));
  assert.ok(manifest.activationEvents.includes("onLanguage:csv"));
  assert.ok(manifest.activationEvents.includes("onLanguage:markdown"));
});

test("ships the repository MIT license with the extension", () => {
  assert.equal(manifest.license, "SEE LICENSE IN LICENSE");
  const license = fs.readFileSync(path.join(extensionDirectory, "LICENSE"), "utf8");
  assert.match(license, /^MIT License$/m);
  assert.match(license, /Copyright \(c\) 2026 Marksheet project contributors/);
});
