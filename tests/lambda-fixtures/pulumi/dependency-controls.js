"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

test("test_should_load_the_exact_patched_sdk_commonjs_exports", () => {
    for (const [name, expected] of Object.entries({
        "@pulumi/pulumi": "3.284.0", "@pulumi/aws": "7.58.0",
    })) assert.equal(require(name + "/package.json").version, expected);
    assert.equal(typeof require("@pulumi/pulumi").secret, "function");
    assert.equal(typeof require("@pulumi/aws").sfn.StateMachine, "function");
});

test("test_should_omit_removed_npm_packaging_dependencies_from_lockfile_and_node_modules", () => {
    const lock = JSON.parse(fs.readFileSync(path.join(__dirname, "package-lock.json"), "utf8"));
    assert.equal(lock.lockfileVersion, 3);
    const removed = [
        "@npmcli/arborist", "@npmcli/map-workspaces", "npm-packlist",
        "glob", "minimatch", "tar", "postcss-selector-parser",
        "http-cache-semantics", "brace-expansion", "undici",
    ];
    for (const name of removed) {
        assert.equal(lock.packages["node_modules/" + name], undefined, name + " should not remain in lockfile");
        assert.equal(fs.existsSync(path.join(__dirname, "node_modules", name)), false, name + " should not be installed");
    }
});

test("test_should_pin_only_registry_sha512_packages_with_patched_transitive_floors", () => {
    const lock = JSON.parse(fs.readFileSync(path.join(__dirname, "package-lock.json"), "utf8"));
    for (const [key, entry] of Object.entries(lock.packages)) {
        if (!key) continue;
        assert(entry.resolved.startsWith("https://registry.npmjs.org/"), key + " must resolve from registry.npmjs.org");
        assert(entry.integrity.startsWith("sha512-"), key + " must have sha512 integrity");
    }
    const semverPkg = require("semver/package.json");
    assert.equal(semverPkg.version.startsWith("7."), true);
    const [major, minor, patch] = semverPkg.version.split(".").map(Number);
    assert(major > 7 || (major === 7 && (minor > 8 || (minor === 8 && patch >= 6))),
        "semver must be >= 7.8.6, got " + semverPkg.version);
});
