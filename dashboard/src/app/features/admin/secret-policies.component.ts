// src/app/features/admin/secret-policies.component.ts
//
// Issue #49 (part 3 of the #27 key-level-ACL breakdown) — admin
// dashboard for managing group->key secret ACL rules. Builds on
// issue #48's /admin/secret-policies CRUD endpoints and
// checkSecretSetPolicy / secretpolicy.Check enforcement.
//
// The server is the authoritative gate (adminMiddleware); the
// admin route guard here is UX-only, same convention as the
// feature-32 operator-certs page.
//
// One screen, two flows:
//   1. Create — admin picks an action ("set" or "reveal"), a key
//      pattern (exact key or "PREFIX_*"), and the group permitted
//      to perform that action against matching keys.
//   2. List + delete — every existing rule in a table, with a
//      delete button per row.
//
// Denials produced by these rules are recorded server-side as
// `secret_policy_deny` audit events (visible on the Audit page);
// this page only manages the rules themselves.

import { Component, OnInit } from '@angular/core';
import { CommonModule } from '@angular/common';
import {
  FormBuilder, FormGroup, ReactiveFormsModule, Validators,
} from '@angular/forms';
import { HttpErrorResponse } from '@angular/common/http';

import { ApiService } from '../../core/services/api.service';
import { SecretPolicyRule } from '../../shared/models';

@Component({
  selector: 'app-secret-policies',
  standalone: true,
  imports: [CommonModule, ReactiveFormsModule],
  template: `
<div class="page">
  <header class="page-header">
    <h1>Secret Policies</h1>
    <p class="lede">
      Restrict which <strong>group</strong> may set or reveal secret env
      vars matching a key pattern. Keys with no matching rule are
      unrestricted (default-allow). Every create/delete and every
      enforcement denial is recorded in the audit log.
    </p>
  </header>

  <!-- ── Create ───────────────────────────────────────── -->
  <section class="panel">
    <h2>New rule</h2>

    <form [formGroup]="createForm" (ngSubmit)="create()" novalidate>
      <div class="row row--grid">
        <label>
          <span class="label">ACTION</span>
          <select class="input" formControlName="action">
            <option value="set">set</option>
            <option value="reveal">reveal</option>
          </select>
        </label>

        <label>
          <span class="label">KEY PATTERN</span>
          <input class="input mono" formControlName="key_pattern"
                 autocomplete="off" placeholder="AWS_SECRET_ACCESS_KEY or HF_*" />
          <span class="hint">Exact key name, or a "PREFIX_*" wildcard.</span>
        </label>

        <label>
          <span class="label">GROUP</span>
          <input class="input mono" formControlName="group"
                 autocomplete="off" placeholder="sre" />
          <span class="hint">Only members of this group may perform
            ACTION against matching keys — admins included.</span>
        </label>
      </div>

      <div *ngIf="createError" class="errors">
        <div class="errors__title">
          <span class="material-icons">error</span>
          Server rejected rule
        </div>
        <pre class="errors__body">{{ createError }}</pre>
      </div>

      <div class="actions">
        <button type="submit" class="btn btn--primary"
                [disabled]="createForm.invalid || creating">
          <span class="material-icons">add_moderator</span>
          {{ creating ? 'Adding…' : 'Add rule' }}
        </button>
      </div>
    </form>
  </section>

  <!-- ── Rules list ───────────────────────────────────── -->
  <section class="panel">
    <h2>
      Rules <span class="count" *ngIf="rules">({{ rules.length }})</span>
    </h2>
    <p *ngIf="loadError" class="errors__body">{{ loadError }}</p>

    <table *ngIf="rules && rules.length > 0" class="rule-table">
      <thead>
        <tr>
          <th>Action</th>
          <th>Key pattern</th>
          <th>Group</th>
          <th>Created by</th>
          <th>Created at</th>
          <th></th>
        </tr>
      </thead>
      <tbody>
        <tr *ngFor="let r of rules">
          <td class="mono">{{ r.action }}</td>
          <td class="mono">{{ r.key_pattern }}</td>
          <td class="mono">{{ r.group }}</td>
          <td class="mono">{{ r.created_by }}</td>
          <td>{{ r.created_at }}</td>
          <td>
            <button type="button" class="btn-ghost"
                    [disabled]="deletingId === r.id"
                    (click)="remove(r)">
              <span class="material-icons">delete</span>
              {{ deletingId === r.id ? 'Removing…' : 'Remove' }}
            </button>
          </td>
        </tr>
      </tbody>
    </table>

    <p *ngIf="rules && rules.length === 0" class="env-empty">
      No secret-policy rules. Every key is currently unrestricted.
    </p>

    <div *ngIf="deleteError" class="errors">
      <div class="errors__title">
        <span class="material-icons">error</span>
        Remove failed
      </div>
      <pre class="errors__body">{{ deleteError }}</pre>
    </div>

    <div class="actions">
      <button type="button" class="btn btn--secondary" (click)="load()">
        <span class="material-icons">refresh</span> Refresh
      </button>
    </div>
  </section>
</div>
  `,
  styles: [`
    .page { display: flex; flex-direction: column; gap: 16px; max-width: 960px; padding: 16px; }
    .page-header h1 { margin: 0 0 4px 0; font-family: var(--font-ui); font-size: 18px; letter-spacing: 0.05em; }
    .lede { color: var(--color-muted); font-size: 12px; margin: 0; }

    .panel {
      border: 1px solid var(--color-border);
      border-radius: var(--radius-sm);
      background: var(--color-surface);
      padding: 16px 20px;
    }
    .panel h2 {
      margin: 0 0 12px 0; display: flex; align-items: center; gap: 6px;
      font-family: var(--font-ui); font-size: 13px; letter-spacing: 0.1em; color: var(--color-accent);
      text-transform: uppercase;
    }
    .panel h2 .count { color: var(--color-muted); font-size: 11px; font-weight: normal; }

    form { display: flex; flex-direction: column; gap: 12px; }
    .row--grid { display: grid; grid-template-columns: 120px 1fr 1fr; gap: 12px; }

    .label {
      font-family: var(--font-ui);
      font-size: 10px; letter-spacing: 0.1em;
      color: var(--color-accent);
      text-transform: uppercase;
    }
    .hint { font-size: 10px; color: var(--color-muted); margin-top: 2px; }

    .input {
      background: var(--color-bg);
      border: 1px solid var(--color-border);
      border-radius: var(--radius-sm);
      color: #e8edf2;
      font-size: 12px;
      padding: 8px 10px;
      width: 100%;
      font-family: var(--font-mono);
    }
    .input:focus { outline: none; border-color: var(--color-accent); }
    .mono { font-family: var(--font-mono); }

    .actions { display: flex; gap: 8px; margin-top: 8px; }
    .btn {
      display: inline-flex; align-items: center; gap: 6px;
      padding: 8px 16px;
      font-family: var(--font-ui); font-size: 11px; letter-spacing: 0.08em;
      border-radius: var(--radius-sm);
      cursor: pointer;
      transition: background 0.12s, border-color 0.12s;
      border: 1px solid transparent;
    }
    .btn--secondary {
      background: var(--color-surface); border-color: var(--color-border);
      color: #e8edf2;
    }
    .btn--secondary:hover:not(:disabled) { border-color: var(--color-accent-dim); }
    .btn--primary {
      background: rgba(192, 132, 252, 0.16);
      border-color: var(--color-accent);
      color: var(--color-accent);
    }
    .btn--primary:hover:not(:disabled) { background: rgba(192, 132, 252, 0.24); }
    .btn:disabled { opacity: 0.45; cursor: not-allowed; }
    .btn-ghost {
      background: transparent; border: 1px solid var(--color-border);
      color: var(--color-muted); font-size: 11px;
      padding: 6px 10px;
      border-radius: var(--radius-sm); cursor: pointer;
      display: inline-flex; align-items: center; gap: 4px;
    }
    .btn-ghost:hover:not(:disabled) { color: #ff9b9b; border-color: rgba(255, 82, 82, 0.4); }
    .btn-ghost:disabled { opacity: 0.4; cursor: not-allowed; }

    .errors {
      padding: 10px 14px;
      border-radius: var(--radius-sm);
      font-size: 12px;
      background: rgba(255, 82, 82, 0.08); border: 1px solid rgba(255, 82, 82, 0.3); color: #ff9b9b;
    }
    .errors__title { display: flex; align-items: center; gap: 6px; font-weight: bold; }
    .errors__body { margin: 4px 0 0 0; font-family: var(--font-mono); font-size: 11px; white-space: pre-wrap; }

    .env-empty {
      color: var(--color-muted); font-size: 12px;
      padding: 14px; border: 1px dashed var(--color-border);
      border-radius: var(--radius-sm); text-align: center;
    }

    .rule-table {
      width: 100%; border-collapse: collapse; font-size: 11px; margin-bottom: 12px;
    }
    .rule-table th, .rule-table td {
      text-align: left; padding: 6px 8px;
      border-bottom: 1px solid var(--color-border);
    }
    .rule-table th {
      color: var(--color-muted); font-family: var(--font-ui);
      font-size: 10px; letter-spacing: 0.1em; text-transform: uppercase;
    }
  `],
})
export class SecretPoliciesComponent implements OnInit {
  readonly createForm: FormGroup;

  creating = false;
  createError: string | null = null;

  rules: SecretPolicyRule[] | null = null;
  loadError: string | null = null;

  deletingId: string | null = null;
  deleteError: string | null = null;

  constructor(private fb: FormBuilder, private api: ApiService) {
    this.createForm = this.fb.group({
      action:      ['set', [Validators.required]],
      key_pattern: ['', [Validators.required, Validators.minLength(1)]],
      group:       ['', [Validators.required, Validators.minLength(1)]],
    });
  }

  ngOnInit(): void {
    this.load();
  }

  create(): void {
    if (this.createForm.invalid || this.creating) return;
    this.createError = null;
    this.creating = true;

    const raw = this.createForm.getRawValue() as {
      action: 'set' | 'reveal'; key_pattern: string; group: string;
    };

    this.api.createSecretPolicy({
      action:      raw.action,
      key_pattern: raw.key_pattern.trim(),
      group:       raw.group.trim(),
    }).subscribe({
      next: () => {
        this.creating = false;
        this.createForm.patchValue({ key_pattern: '', group: '' });
        this.load();
      },
      error: (err: HttpErrorResponse) => {
        this.creating = false;
        this.createError = this._formatError(err, 'Rule creation failed.');
      },
    });
  }

  load(): void {
    this.loadError = null;
    this.api.listSecretPolicies().subscribe({
      next: resp => {
        this.rules = resp.rules ?? [];
      },
      error: (err: HttpErrorResponse) => {
        this.rules = null;
        this.loadError = this._formatError(err, 'Failed to load rules.');
      },
    });
  }

  remove(rule: SecretPolicyRule): void {
    if (this.deletingId) return;
    this.deleteError = null;
    this.deletingId = rule.id;

    this.api.deleteSecretPolicy(rule.id).subscribe({
      next: () => {
        this.deletingId = null;
        this.load();
      },
      error: (err: HttpErrorResponse) => {
        this.deletingId = null;
        this.deleteError = this._formatError(err, 'Remove failed.');
      },
    });
  }

  private _formatError(err: HttpErrorResponse, fallback: string): string {
    if (err.status === 0) return 'Network unreachable.';
    if (err.status === 403) return 'Admin role required. Your JWT lacks role=admin.';
    if (err.status === 401) return 'Session expired. Please sign in again.';
    const body = err.error;
    if (body && typeof body === 'object' && typeof body.error === 'string') {
      return `${err.status}: ${body.error}`;
    }
    if (typeof body === 'string' && body !== '') return `${err.status}: ${body}`;
    return `${err.status}: ${err.statusText || fallback}`;
  }
}
