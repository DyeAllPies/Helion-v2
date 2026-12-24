// e2e/specs/admin-operator-certs.spec.ts
//
// Feature 32 — operator-cert admin page.
//
// The E2E overlay (docker-compose.e2e.yml) serves the REST listener
// over HTTPS with HELION_REST_CLIENT_CERT_REQUIRED=warn, and
// POST /admin/operator-certs is mounted there. The spec depends on
// it: a 404 from that route fails the spec. We verify:
//
//   - Sidebar link is visible to admins (isAdmin$ wiring).
//   - Route loads the component + renders its three panels.
//   - Password-generation helper is wired (crypto.getRandomValues
//     path doesn't throw).
//   - Form-field validators fire on bad input (client-side mirror
//     of the server validator — stops obvious typos before round-
//     tripping).
//   - Server-side admin gate: a non-admin POST is refused with 403.
//   - Issue → download-ack → revoke round-trip through the UI.
//
// Related features validated in passing:
//   - Feature 35 — isAdmin$ observable derives from the JWT role
//     claim (operator-certs nav link only renders when true).
//   - Feature 37 — the server's admin check refuses a non-admin POST.
//   - Feature 39 — the round-trip needs the overlay's HTTPS listener.

import { test, expect } from '../fixtures/auth.fixture';
import { getRootToken, API_URL } from '../fixtures/cluster.fixture';

test.describe('Operator Certs admin page (feature 32)', () => {

  test('sidebar shows Operator Certs link for admin', async ({ authedPage: page }) => {
    // The shell renders admin-only nav entries behind isAdmin$. The
    // root token carries role=admin so the link MUST be present;
    // its absence is a regression in shell.component.ts isAdmin$
    // wiring or the app.routes.ts route registration.
    const link = page.locator('a.nav-link:has(.nav-link__label:text-is("Operator Certs"))');
    await expect(link).toBeVisible();
    await expect(link.locator('.material-icons')).toHaveText('verified_user');
  });

  test('clicking the link loads the page with all three panels', async ({ authedPage: page }) => {
    await page.click('a.nav-link:has(.nav-link__label:text-is("Operator Certs"))');
    await expect(page).toHaveURL(/\/admin\/operator-certs/);

    await expect(page.locator('h1:text-is("Operator Certificates")')).toBeVisible();
    await expect(page.locator('section.panel h2:text-is("Issue new cert")')).toBeVisible();
    await expect(page.locator('section.panel h2:text-is("Revoke a cert")')).toBeVisible();
    // Revocations list (empty state on fresh E2E volume).
    await expect(
      page.locator('section.panel h2').filter({ hasText: /Revoked certs/ }),
    ).toBeVisible();
  });

  test('generate-password button fills a ≥8-char value', async ({ authedPage: page }) => {
    await page.click('a.nav-link:has(.nav-link__label:text-is("Operator Certs"))');
    await expect(page).toHaveURL(/\/admin\/operator-certs/);

    const pwInput = page.locator('input[formControlName="p12_password"]');
    // Defensive: GEN wires to crypto.getRandomValues — a length
    // assertion lets a future entropy-source swap (e.g. to Web
    // Crypto deriveKey) remain spec-compliant without breaking
    // the test.
    await page.click('button.btn-ghost:has(.material-icons:text-is("casino"))');
    const value = await pwInput.inputValue();
    expect(value.length).toBeGreaterThanOrEqual(8);
  });

  test('bogus common name triggers the client-side validator', async ({ authedPage: page }) => {
    await page.click('a.nav-link:has(.nav-link__label:text-is("Operator Certs"))');
    await expect(page).toHaveURL(/\/admin\/operator-certs/);

    // CN with '=' is rejected by the client mirror (the server
    // validator refuses it too; mirror is defense-in-depth UX).
    await page.fill('input[formControlName="common_name"]', 'bad=cn@ops');
    await page.fill('input[formControlName="p12_password"]', 'longenoughpassword');
    // Issue button must be disabled when CN is invalid, regardless
    // of the rest of the form being filled.
    await expect(
      page.locator('button.btn--primary:has-text("Issue cert")'),
    ).toBeDisabled();
  });

  test('non-admin token cannot reach /admin/operator-certs POST handler', async () => {
    // Feature 37 contract: any /admin/* route refuses a non-admin
    // JWT server-side. This is load-bearing independent of the
    // client-side route guard (the route guard is UX-only — a
    // compromised dashboard must still fail closed server-side).
    // Mintable non-admin roles today are `node` and `job`.
    const rootToken = getRootToken();
    const mintResp = await fetch(`${API_URL}/admin/tokens`, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${rootToken}`,
        'Content-Type': 'application/json',
      },
      body: JSON.stringify({
        subject:   `e2e-opcert-nonadmin-${Date.now()}`,
        role:      'node',
        ttl_hours: 1,
      }),
    });
    expect([200, 201]).toContain(mintResp.status);
    const { token: nodeToken } = await mintResp.json() as { token: string };

    const denyResp = await fetch(`${API_URL}/admin/operator-certs`, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${nodeToken}`,
        'Content-Type': 'application/json',
      },
      body: JSON.stringify({
        common_name:  'deny-me@ops',
        p12_password: 'correcthorsebatterystaple',
      }),
    });
    expect(denyResp.status).toBe(403);
  });

  // ── Round-trip test ─────────────────────────────────────────
  //
  // Exercises the full UI issue → download-ack → revoke flow against
  // POST /admin/operator-certs, which the E2E overlay mounts (HTTPS,
  // tier `warn`). A 404 from the route fails the spec.

  test('issue → download → revoke round-trip for a synthesised CN', async ({ authedPage: page }) => {
    test.setTimeout(60_000);

    await page.click('a.nav-link:has(.nav-link__label:text-is("Operator Certs"))');
    await expect(page).toHaveURL(/\/admin\/operator-certs/);

    const cn = `e2e-cert-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}@ops`;

    await page.fill('input[formControlName="common_name"]', cn);
    await page.fill('input[formControlName="ttl_days"]', '1');
    await page.click('button.btn-ghost:has(.material-icons:text-is("casino"))');

    const [issueResp] = await Promise.all([
      page.waitForResponse(r =>
        r.url().includes('/admin/operator-certs') && r.request().method() === 'POST',
        { timeout: 15_000 },
      ),
      page.click('button.btn--primary:has-text("Issue cert")'),
    ]);
    expect(issueResp.status()).toBe(200);

    const resultPanel = page.locator('section.panel--result');
    await expect(resultPanel).toBeVisible({ timeout: 15_000 });

    const serial = (await resultPanel.locator('dl.kv dd').nth(1).textContent())?.trim() ?? '';
    expect(serial).toMatch(/^[0-9a-f]+$/);

    // Password must be visible exactly once; confirming disappears.
    await expect(resultPanel.locator('.pw-display')).toBeVisible();
    await resultPanel.locator('label.confirm input[type="checkbox"]').check();
    await expect(resultPanel.locator('.pw-display')).toHaveCount(0);

    // Revoke the just-issued serial.
    await page.fill('input[formControlName="serial"]', serial);
    await page.fill('input[formControlName="reason"]', 'e2e round-trip');
    const [revokeResp] = await Promise.all([
      page.waitForResponse(r =>
        r.url().includes(`/admin/operator-certs/${serial}/revoke`),
        { timeout: 15_000 },
      ),
      page.click('button.btn--primary:has-text("Revoke")'),
    ]);
    expect([200, 201]).toContain(revokeResp.status());

    // Revocations list updates on refresh.
    await page.click('button.btn--secondary:has(.material-icons:text-is("refresh"))');
    await expect(
      page.locator(`table.rev-table tbody tr:has(td.mono:text-is("${serial}"))`),
    ).toBeVisible({ timeout: 10_000 });
  });
});
