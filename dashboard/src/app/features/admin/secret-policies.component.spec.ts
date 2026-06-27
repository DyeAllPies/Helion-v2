// src/app/features/admin/secret-policies.component.spec.ts
//
// Issue #49 — component tests for the secret-policy admin
// dashboard. Covers create, list, delete, and the same
// 403-mapping convention as operator-certs.component.spec.ts.

import { ComponentFixture, TestBed } from '@angular/core/testing';
import { provideHttpClient } from '@angular/common/http';
import {
  HttpTestingController, provideHttpClientTesting,
} from '@angular/common/http/testing';
import { NoopAnimationsModule } from '@angular/platform-browser/animations';

import { SecretPoliciesComponent } from './secret-policies.component';
import { ApiService } from '../../core/services/api.service';

describe('SecretPoliciesComponent', () => {
  let component: SecretPoliciesComponent;
  let fixture: ComponentFixture<SecretPoliciesComponent>;
  let httpMock: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      imports: [SecretPoliciesComponent, NoopAnimationsModule],
      providers: [
        ApiService,
        provideHttpClient(),
        provideHttpClientTesting(),
      ],
    });
    fixture = TestBed.createComponent(SecretPoliciesComponent);
    component = fixture.componentInstance;
    httpMock = TestBed.inject(HttpTestingController);

    // ngOnInit triggers an initial list GET.
    fixture.detectChanges();
    const initReq = httpMock.expectOne(r => r.url.endsWith('/admin/secret-policies'));
    initReq.flush({ total: 0, rules: [] });
  });

  afterEach(() => httpMock.verify());

  // ── Form validation ─────────────────────────────────

  it('create form rejects empty key_pattern', () => {
    component.createForm.patchValue({ key_pattern: '', group: 'sre' });
    expect(component.createForm.invalid).toBeTrue();
  });

  it('create form rejects empty group', () => {
    component.createForm.patchValue({ key_pattern: 'HF_TOKEN', group: '' });
    expect(component.createForm.invalid).toBeTrue();
  });

  it('create form defaults action to set', () => {
    expect(component.createForm.value.action).toBe('set');
  });

  // ── Create flow ──────────────────────────────────────

  it('create() POSTs the form values and reloads the list', () => {
    component.createForm.patchValue({
      action: 'reveal', key_pattern: 'AWS_SECRET_ACCESS_KEY', group: 'sre',
    });
    component.create();

    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/secret-policies') && r.method === 'POST');
    expect(req.request.body).toEqual({
      action: 'reveal', key_pattern: 'AWS_SECRET_ACCESS_KEY', group: 'sre',
    });
    req.flush({
      id: 'rule-1', action: 'reveal', key_pattern: 'AWS_SECRET_ACCESS_KEY',
      group: 'sre', created_at: '2026-06-27T00:00:00Z', created_by: 'user:root',
    });

    const listReq = httpMock.expectOne(r =>
      r.url.endsWith('/admin/secret-policies') && r.method === 'GET');
    listReq.flush({
      total: 1,
      rules: [{
        id: 'rule-1', action: 'reveal', key_pattern: 'AWS_SECRET_ACCESS_KEY',
        group: 'sre', created_at: '2026-06-27T00:00:00Z', created_by: 'user:root',
      }],
    });

    expect(component.rules?.length).toBe(1);
    // Key pattern + group are cleared so a re-add doesn't reuse stale text.
    expect(component.createForm.value.key_pattern).toBe('');
    expect(component.createForm.value.group).toBe('');
  });

  it('create() maps 403 to an admin-required message', () => {
    component.createForm.patchValue({ key_pattern: 'HF_TOKEN', group: 'ml-training' });
    component.create();
    const req = httpMock.expectOne(r => r.url.endsWith('/admin/secret-policies'));
    req.flush({ error: 'forbidden' }, { status: 403, statusText: 'Forbidden' });

    expect(component.createError).toMatch(/admin role required/i);
  });

  // ── List ─────────────────────────────────────────────

  it('load() populates the rules array', () => {
    component.load();
    const req = httpMock.expectOne(r => r.url.endsWith('/admin/secret-policies'));
    req.flush({
      total: 2,
      rules: [
        { id: 'r1', action: 'set', key_pattern: 'HF_TOKEN', group: 'ml', created_at: '', created_by: '' },
        { id: 'r2', action: 'reveal', key_pattern: 'AWS_*', group: 'sre', created_at: '', created_by: '' },
      ],
    });
    expect(component.rules?.length).toBe(2);
  });

  it('load() surfaces a load error inline', () => {
    component.load();
    const req = httpMock.expectOne(r => r.url.endsWith('/admin/secret-policies'));
    req.flush({ error: 'forbidden' }, { status: 403, statusText: 'Forbidden' });
    expect(component.loadError).toMatch(/admin role required/i);
  });

  // ── Delete flow ──────────────────────────────────────

  it('remove() DELETEs the rule and reloads the list', () => {
    const rule = { id: 'r1', action: 'set' as const, key_pattern: 'HF_TOKEN', group: 'ml', created_at: '', created_by: '' };
    component.remove(rule);

    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/secret-policies/r1') && r.method === 'DELETE');
    req.flush(null);

    const listReq = httpMock.expectOne(r => r.url.endsWith('/admin/secret-policies'));
    listReq.flush({ total: 0, rules: [] });

    expect(component.deletingId).toBeNull();
    expect(component.rules?.length).toBe(0);
  });

  it('remove() surfaces a delete error inline', () => {
    const rule = { id: 'r1', action: 'set' as const, key_pattern: 'HF_TOKEN', group: 'ml', created_at: '', created_by: '' };
    component.remove(rule);

    const req = httpMock.expectOne(r => r.url.endsWith('/admin/secret-policies/r1'));
    req.flush({ error: 'not found' }, { status: 404, statusText: 'Not Found' });

    expect(component.deleteError).toContain('not found');
    expect(component.deletingId).toBeNull();
  });
});
