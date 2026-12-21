import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "../..");

test("Ultraroute logo and favicon exist and are optimized for fast loading", () => {
  const logoPath = path.join(ROOT, "frontend/public/branding/ultraroute-logo.png");
  const faviconPath = path.join(ROOT, "frontend/public/branding/ultraroute-favicon.png");

  assert.ok(fs.existsSync(logoPath), "ultraroute-logo.png must exist");
  assert.ok(fs.existsSync(faviconPath), "ultraroute-favicon.png must exist");

  const logoSize = fs.statSync(logoPath).size;
  const faviconSize = fs.statSync(faviconPath).size;

  assert.ok(logoSize > 1000 && logoSize < 500_000, `logo size should be < 500KB (got ${logoSize})`);
  assert.ok(faviconSize > 500 && faviconSize < 100_000, `favicon size should be < 100KB (got ${faviconSize})`);
});

test("Login page uses Ultraroute branding without Donate UI", () => {
  const loginPage = fs.readFileSync(path.join(ROOT, "frontend/src/pages/login/page.tsx"), "utf8");
  const signIn = fs.readFileSync(path.join(ROOT, "frontend/src/components/ui/sign-in.tsx"), "utf8");

  assert.match(loginPage, /Ultraroute/);
  assert.doesNotMatch(loginPage, /9Router/i);
  assert.doesNotMatch(loginPage, /donate|paypal/i);

  assert.match(signIn, /\/branding\/ultraroute-logo\.png/);
  assert.doesNotMatch(signIn, /donate|paypal/i);
});

test("Header, config, and README remove Donate section and links", () => {
  const header = fs.readFileSync(path.join(ROOT, "frontend/src/shared/components/Header.jsx"), "utf8");
  const config = fs.readFileSync(path.join(ROOT, "frontend/src/shared/constants/config.js"), "utf8");
  const readme = fs.readFileSync(path.join(ROOT, "README.md"), "utf8");

  assert.doesNotMatch(header, /donate|paypal/i);
  assert.doesNotMatch(config, /donateUrl|paypal/i);
  assert.doesNotMatch(readme, /donate|paypal/i);
  assert.match(readme, /^# Ultraroute/m);
  assert.match(readme, /ultraroute-logo\.png/);
});

test("Sidebar and Navigation render Ultraroute logo without flex collapse", () => {
  const sidebar = fs.readFileSync(path.join(ROOT, "frontend/src/shared/components/Sidebar.jsx"), "utf8");
  const nav = fs.readFileSync(path.join(ROOT, "frontend/src/pages/landing/components/Navigation.jsx"), "utf8");

  assert.match(sidebar, /\/branding\/ultraroute-logo\.png[^>]*shrink-0/);
  assert.match(nav, /\/branding\/ultraroute-logo\.png[^>]*shrink-0/);
  assert.doesNotMatch(sidebar, /9router<\/code>/i);
});
