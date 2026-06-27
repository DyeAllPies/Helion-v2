// src/app/features/ml/upload-dataset-dialog.component.ts
//
// Modal that drives the browse → upload → register flow for datasets
// (issue #46, part 3 of the #24 breakdown). Small files go through the
// single-shot POST /api/datasets/upload-url primitive (#44); files over
// PART_SIZE_BYTES are split client-side and driven through the
// multipart-init/-part/-complete/-abort primitives (#45) so a failed
// part can be retried on its own instead of restarting the whole
// upload. Once the bytes land in the artifact store, this dialog makes
// the existing POST /api/datasets call itself (unlike
// RegisterDatasetDialogComponent, which only returns a draft request
// for the parent to submit — there the URI is known up front; here it
// isn't known until the upload finishes).

import { Component } from '@angular/core';
import { CommonModule } from '@angular/common';
import { FormsModule } from '@angular/forms';
import { MatDialogModule, MatDialogRef } from '@angular/material/dialog';
import { MatFormFieldModule } from '@angular/material/form-field';
import { MatInputModule } from '@angular/material/input';
import { MatButtonModule } from '@angular/material/button';
import { MatProgressBarModule } from '@angular/material/progress-bar';
import { HttpEventType, HttpResponse } from '@angular/common/http';
import { firstValueFrom } from 'rxjs';

import { ApiService } from '../../core/services/api.service';
import { Dataset, DatasetMultipartPart } from '../../shared/models';
import { parseTags } from './register-dataset-dialog.component';

/** Matches the coordinator's datasetUploadKey() so the single-shot
 * S3 path (which never round-trips through the coordinator) can
 * derive the final s3:// URI itself — see deriveS3UriFromPresignedUrl. */
export function datasetUploadKey(name: string, version: string): string {
  return `datasets/${name}/${version}/upload`;
}

/**
 * deriveS3UriFromPresignedUrl recovers the final `s3://bucket/key` URI
 * from a presigned PUT URL. Needed only for the single-shot S3 path:
 * unlike the proxy and multipart-complete responses, a direct S3 PUT
 * never tells the browser what URI it just wrote to, so the bucket has
 * to be read back out of the URL minio itself signed. Path-style URLs
 * carry `/<bucket>/<key>`; virtual-hosted-style carry the bucket as the
 * leading host label and just `/<key>` in the path.
 */
export function deriveS3UriFromPresignedUrl(presignedUrl: string, key: string): string {
  const u = new URL(presignedUrl);
  const path = decodeURIComponent(u.pathname).replace(/^\/+/, '');
  if (path === key) {
    const bucket = u.hostname.split('.')[0];
    return `s3://${bucket}/${key}`;
  }
  if (path.endsWith(`/${key}`)) {
    const bucket = path.slice(0, path.length - key.length - 1);
    return `s3://${bucket}/${key}`;
  }
  throw new Error(`could not derive bucket from presigned URL for key "${key}"`);
}

/** Files at or under this size use the single-shot upload-url
 * primitive; larger files are split into multipart parts. Matches the
 * 8 MiB default many S3-compatible backends use for multipart part
 * sizing, well above the artifact backend's PUT proxy's practical
 * single-request size and well under typical browser memory limits
 * for a sliced Blob held in memory per part. */
const PART_SIZE_BYTES = 8 * 1024 * 1024;

type PartState = 'pending' | 'uploading' | 'done' | 'failed';

interface PartProgress {
  partNumber: number;
  state: PartState;
  loaded: number;
  total: number;
  etag?: string;
}

@Component({
  selector: 'app-upload-dataset-dialog',
  standalone: true,
  imports: [
    CommonModule, FormsModule, MatDialogModule,
    MatFormFieldModule, MatInputModule, MatButtonModule, MatProgressBarModule,
  ],
  template: `
<h2 mat-dialog-title>Upload dataset</h2>
<mat-dialog-content>
  <p class="hint">Uploads the file bytes into the artifact store, then registers it.</p>

  <div class="file-picker" *ngIf="!busy">
    <input type="file" (change)="onFileSelected($event)" [disabled]="busy" />
    <span class="file-name" *ngIf="file">{{ file.name }} ({{ formatBytes(file.size) }})</span>
  </div>

  <mat-form-field appearance="outline" class="full">
    <mat-label>Name</mat-label>
    <input matInput [(ngModel)]="name" required autocomplete="off" name="name"
           pattern="[a-z0-9._-]+" [disabled]="busy" />
  </mat-form-field>

  <mat-form-field appearance="outline" class="full">
    <mat-label>Version</mat-label>
    <input matInput [(ngModel)]="version" required autocomplete="off" name="version" [disabled]="busy" />
  </mat-form-field>

  <mat-form-field appearance="outline" class="full">
    <mat-label>Tags (optional, comma-separated key:value)</mat-label>
    <input matInput [(ngModel)]="tagsRaw" autocomplete="off" name="tags"
           placeholder="team:ml, env:prod" [disabled]="busy" />
  </mat-form-field>
  <div class="tag-error" *ngIf="tagError">{{ tagError }}</div>

  <div class="progress" *ngIf="busy || error">
    <mat-progress-bar mode="determinate" [value]="overallPercent()"></mat-progress-bar>
    <div class="progress-label">{{ statusLabel() }}</div>
  </div>

  <div class="error-banner" *ngIf="error">{{ error }}</div>

  <div class="parts" *ngIf="parts.length > 1">
    <div class="part-row" *ngFor="let p of parts">
      part {{ p.partNumber }} — {{ p.state }}
      <button mat-button *ngIf="p.state === 'failed'" (click)="retryPart(p)">Retry</button>
    </div>
  </div>
</mat-dialog-content>
<mat-dialog-actions align="end">
  <button mat-button (click)="cancel()">{{ busy ? 'Cancel upload' : 'Cancel' }}</button>
  <button mat-flat-button color="primary"
          [disabled]="!canSubmit()"
          (click)="submit()">Upload</button>
</mat-dialog-actions>
  `,
  styles: [`
    .full { width: 100%; margin-bottom: 8px; display: block; }
    .hint { font-size: 12px; color: var(--color-muted); margin-bottom: 16px; }
    .file-picker { margin-bottom: 16px; display: flex; align-items: center; gap: 8px; }
    .file-name { font-size: 12px; color: var(--color-muted); }
    .tag-error { color: var(--color-error); font-size: 11px; margin: -4px 0 8px 0; }
    .progress { margin: 12px 0; }
    .progress-label { font-size: 12px; color: var(--color-muted); margin-top: 4px; }
    .error-banner { color: var(--color-error); font-size: 12px; margin-bottom: 8px; }
    .parts { max-height: 140px; overflow-y: auto; font-size: 12px; }
    .part-row { display: flex; align-items: center; gap: 8px; padding: 2px 0; }
  `],
})
export class UploadDatasetDialogComponent {
  name = '';
  version = '';
  tagsRaw = '';
  tagError = '';

  file: File | null = null;
  busy = false;
  error = '';
  aborted = false;

  parts: PartProgress[] = [];
  singleShotLoaded = 0;

  private multipartToken: string | null = null;

  constructor(
    private api: ApiService,
    private ref: MatDialogRef<UploadDatasetDialogComponent, Dataset | undefined>,
  ) {}

  onFileSelected(e: Event): void {
    const input = e.target as HTMLInputElement;
    this.file = input.files && input.files.length > 0 ? input.files[0] : null;
  }

  canSubmit(): boolean {
    return !this.busy && !!this.file && !!this.name && !!this.version;
  }

  formatBytes(n: number): string {
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
    if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MiB`;
    return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
  }

  overallPercent(): number {
    if (!this.file) return 0;
    if (this.parts.length > 1) {
      const loaded = this.parts.reduce((sum, p) => sum + p.loaded, 0);
      return Math.min(100, Math.round((loaded / this.file.size) * 100));
    }
    return Math.min(100, Math.round((this.singleShotLoaded / this.file.size) * 100));
  }

  statusLabel(): string {
    if (this.error) return this.error;
    if (this.parts.length > 1) {
      const done = this.parts.filter(p => p.state === 'done').length;
      return `Uploading part ${done + 1} of ${this.parts.length}…`;
    }
    return 'Uploading…';
  }

  async submit(): Promise<void> {
    if (!this.canSubmit() || !this.file) return;

    this.tagError = '';
    let tags: Record<string, string> | undefined;
    if (this.tagsRaw.trim() !== '') {
      const out = parseTags(this.tagsRaw);
      if (out.error) {
        this.tagError = out.error;
        return;
      }
      tags = out.tags;
    }

    this.busy = true;
    this.error = '';
    this.aborted = false;
    const name = this.name.trim();
    const version = this.version.trim();
    const file = this.file;

    try {
      const uri = file.size > PART_SIZE_BYTES
        ? await this.uploadMultipart(name, version, file)
        : await this.uploadSingleShot(name, version, file);
      if (this.aborted) return;

      const dataset = await firstValueFrom(this.api.registerDataset({
        name, version, uri, size_bytes: file.size, tags,
      }));
      this.ref.close(dataset);
    } catch (err: unknown) {
      if (this.aborted) return;
      this.error = errorMessage(err);
      this.busy = false;
    }
  }

  private async uploadSingleShot(name: string, version: string, file: File): Promise<string> {
    const init = await firstValueFrom(this.api.requestDatasetUploadURL({ name, version }));
    const absolute = /^https?:\/\//i.test(init.url);

    const resp = await this.putWithProgress(init.url, file, loaded => { this.singleShotLoaded = loaded; });
    if (absolute) {
      return init.uri ?? deriveS3UriFromPresignedUrl(init.url, datasetUploadKey(name, version));
    }
    const body = JSON.parse(resp.body as string) as { uri: string };
    return body.uri;
  }

  private async uploadMultipart(name: string, version: string, file: File): Promise<string> {
    const numParts = Math.ceil(file.size / PART_SIZE_BYTES);
    const init = await firstValueFrom(this.api.initDatasetMultipartUpload({ name, version, parts: numParts }));
    this.multipartToken = init.token;
    this.partsInit = init.parts;
    this.parts = init.parts.map(p => ({
      partNumber: p.part_number, state: 'pending', loaded: 0, total: this.partSize(file, p.part_number, numParts),
    }));

    for (const part of init.parts) {
      await this.uploadOnePart(file, part);
      if (this.aborted) throw new Error('upload cancelled');
    }

    const tags = this.parts.map(p => ({ part_number: p.partNumber, etag: p.etag! }));
    const completed = await firstValueFrom(this.api.completeDatasetMultipartUpload({
      token: init.token, parts: tags,
    }));
    this.multipartToken = null;
    return completed.uri;
  }

  private partSize(file: File, partNumber: number, numParts: number): number {
    const start = (partNumber - 1) * PART_SIZE_BYTES;
    const end = partNumber === numParts ? file.size : Math.min(file.size, start + PART_SIZE_BYTES);
    return end - start;
  }

  private async uploadOnePart(file: File, part: DatasetMultipartPart): Promise<void> {
    const progress = this.parts.find(p => p.partNumber === part.part_number)!;
    progress.state = 'uploading';
    const start = (part.part_number - 1) * PART_SIZE_BYTES;
    const end = Math.min(file.size, start + PART_SIZE_BYTES);
    const slice = file.slice(start, end);

    try {
      const resp = await this.putWithProgress(part.url, slice, loaded => { progress.loaded = loaded; });
      const absolute = /^https?:\/\//i.test(part.url);
      progress.etag = absolute
        ? (resp.headers.get('ETag') ?? '').replace(/^"|"$/g, '')
        : (JSON.parse(resp.body as string) as { etag: string }).etag;
      progress.state = 'done';
      progress.loaded = progress.total;
    } catch (err) {
      progress.state = 'failed';
      throw err;
    }
  }

  /**
   * retryPart re-uploads only the bytes for one failed part, using the
   * same part URL the original multipart-init call handed out — this
   * is the "retry-from-byte-N" the issue calls for: a failed part never
   * forces the whole file to restart.
   */
  async retryPart(p: PartProgress): Promise<void> {
    if (!this.file || !this.multipartToken) return;
    const original = this.partsInit?.find(x => x.part_number === p.partNumber);
    if (!original) return;
    this.error = '';
    p.loaded = 0;
    try {
      await this.uploadOnePart(this.file, original);
    } catch (err) {
      this.error = errorMessage(err);
    }
  }

  private partsInit: DatasetMultipartPart[] | null = null;

  private putWithProgress(url: string, body: Blob, onProgress: (loaded: number) => void): Promise<HttpResponse<unknown>> {
    return new Promise((resolve, reject) => {
      this.api.putUploadBytes(url, body).subscribe({
        next: event => {
          if (event.type === HttpEventType.UploadProgress && event.total) {
            onProgress(event.loaded);
          } else if (event.type === HttpEventType.Response) {
            resolve(event as HttpResponse<unknown>);
          }
        },
        error: reject,
      });
    });
  }

  cancel(): void {
    if (!this.busy) {
      this.ref.close(undefined);
      return;
    }
    this.aborted = true;
    if (this.multipartToken) {
      this.api.abortDatasetMultipartUpload({ token: this.multipartToken }).subscribe();
      this.multipartToken = null;
    }
    this.ref.close(undefined);
  }
}

function errorMessage(err: unknown): string {
  const e = err as { error?: { error?: string }; message?: string };
  return e?.error?.error ?? e?.message ?? 'Upload failed';
}
