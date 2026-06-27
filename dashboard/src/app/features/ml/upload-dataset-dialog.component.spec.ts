// src/app/features/ml/upload-dataset-dialog.component.spec.ts
//
// Unit tests for the browse → upload → register flow (issue #46).
// ApiService is fully mocked — putUploadBytes is driven manually per
// test to simulate the HttpEvent stream (progress + final response)
// a real HttpClient PUT would emit, for both the coordinator-proxy
// shape (file backend) and the presigned-URL shape (S3).

import { ComponentFixture, TestBed, fakeAsync, tick } from '@angular/core/testing';
import { provideAnimations } from '@angular/platform-browser/animations';
import { MatDialogRef } from '@angular/material/dialog';
import { HttpEvent, HttpEventType, HttpHeaders, HttpResponse } from '@angular/common/http';
import { Observable, of, throwError } from 'rxjs';

import {
  UploadDatasetDialogComponent, datasetUploadKey, deriveS3UriFromPresignedUrl,
} from './upload-dataset-dialog.component';
import { ApiService } from '../../core/services/api.service';
import {
  Dataset, DatasetUploadURLResponse, DatasetMultipartInitResponse,
} from '../../shared/models';

function progressThenResponse(loaded: number, total: number, body: string, headers?: HttpHeaders): Observable<HttpEvent<unknown>> {
  return of(
    { type: HttpEventType.UploadProgress, loaded, total } as HttpEvent<unknown>,
    new HttpResponse({ status: 200, body, headers }) as HttpEvent<unknown>,
  );
}

function makeFile(name: string, sizeBytes: number): File {
  return new File([new Uint8Array(sizeBytes)], name);
}

describe('helpers', () => {
  it('datasetUploadKey matches the coordinator layout', () => {
    expect(datasetUploadKey('iris', 'v1')).toBe('datasets/iris/v1/upload');
  });

  it('deriveS3UriFromPresignedUrl: path-style URL', () => {
    const key = 'datasets/iris/v1/upload';
    const uri = deriveS3UriFromPresignedUrl(`https://minio.local:9000/my-bucket/${key}?X-Amz-Signature=abc`, key);
    expect(uri).toBe('s3://my-bucket/datasets/iris/v1/upload');
  });

  it('deriveS3UriFromPresignedUrl: virtual-hosted-style URL', () => {
    const key = 'datasets/iris/v1/upload';
    const uri = deriveS3UriFromPresignedUrl(`https://my-bucket.s3.amazonaws.com/${key}?X-Amz-Signature=abc`, key);
    expect(uri).toBe('s3://my-bucket/datasets/iris/v1/upload');
  });

  it('deriveS3UriFromPresignedUrl: throws when the key cannot be located in the URL', () => {
    expect(() => deriveS3UriFromPresignedUrl('https://example.com/other/path', 'datasets/iris/v1/upload'))
      .toThrowError();
  });
});

describe('UploadDatasetDialogComponent', () => {
  let fixture: ComponentFixture<UploadDatasetDialogComponent>;
  let component: UploadDatasetDialogComponent;
  let apiSpy: jasmine.SpyObj<ApiService>;
  let dialogRef: jasmine.SpyObj<MatDialogRef<unknown, Dataset | undefined>>;

  beforeEach(async () => {
    apiSpy = jasmine.createSpyObj<ApiService>('ApiService', [
      'requestDatasetUploadURL', 'initDatasetMultipartUpload',
      'completeDatasetMultipartUpload', 'abortDatasetMultipartUpload',
      'putUploadBytes', 'registerDataset',
    ]);
    dialogRef = jasmine.createSpyObj<MatDialogRef<unknown, Dataset | undefined>>('MatDialogRef', ['close']);

    await TestBed.configureTestingModule({
      imports: [UploadDatasetDialogComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: MatDialogRef, useValue: dialogRef },
      ],
    }).compileComponents();

    fixture = TestBed.createComponent(UploadDatasetDialogComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => fixture.destroy());

  it('creates', () => expect(component).toBeTruthy());

  it('canSubmit requires a file, name, and version', () => {
    expect(component.canSubmit()).toBeFalse();
    component.file = makeFile('x.csv', 100);
    expect(component.canSubmit()).toBeFalse();
    component.name = 'iris'; component.version = 'v1';
    expect(component.canSubmit()).toBeTrue();
  });

  it('single-shot upload via the coordinator proxy: registers with the proxy-returned URI', fakeAsync(() => {
    component.file = makeFile('iris.csv', 100);
    component.name = 'iris';
    component.version = 'v1';

    const urlResp: DatasetUploadURLResponse = {
      method: 'PUT', url: '/api/datasets/upload-proxy?token=t', expires_at: '2026-01-01T00:00:00Z',
    };
    apiSpy.requestDatasetUploadURL.and.returnValue(of(urlResp));
    apiSpy.putUploadBytes.and.returnValue(progressThenResponse(100, 100, JSON.stringify({ uri: 'file:///root/iris/v1/upload' })));
    apiSpy.registerDataset.and.returnValue(of({
      name: 'iris', version: 'v1', uri: 'file:///root/iris/v1/upload',
      created_at: '2026-01-01T00:00:00Z', created_by: 'tester',
    }));

    component.submit();
    tick();

    expect(apiSpy.registerDataset).toHaveBeenCalledWith(jasmine.objectContaining({
      name: 'iris', version: 'v1', uri: 'file:///root/iris/v1/upload', size_bytes: 100,
    }));
    expect(dialogRef.close).toHaveBeenCalled();
  }));

  it('single-shot upload to a presigned S3 URL: derives the URI itself (no body from S3)', fakeAsync(() => {
    component.file = makeFile('iris.csv', 100);
    component.name = 'iris';
    component.version = 'v1';

    const key = datasetUploadKey('iris', 'v1');
    const urlResp: DatasetUploadURLResponse = {
      method: 'PUT', url: `https://my-bucket.s3.amazonaws.com/${key}?X-Amz-Signature=abc`, expires_at: '2026-01-01T00:00:00Z',
    };
    apiSpy.requestDatasetUploadURL.and.returnValue(of(urlResp));
    apiSpy.putUploadBytes.and.returnValue(progressThenResponse(100, 100, ''));
    apiSpy.registerDataset.and.returnValue(of({
      name: 'iris', version: 'v1', uri: 's3://my-bucket/' + key,
      created_at: '2026-01-01T00:00:00Z', created_by: 'tester',
    }));

    component.submit();
    tick();

    expect(apiSpy.registerDataset).toHaveBeenCalledWith(jasmine.objectContaining({
      uri: 's3://my-bucket/' + key,
    }));
  }));

  it('single-shot upload to a presigned S3 URL: uses the server-computed uri when present, skipping derivation', fakeAsync(() => {
    component.file = makeFile('iris.csv', 100);
    component.name = 'iris';
    component.version = 'v1';

    const key = datasetUploadKey('iris', 'v1');
    const urlResp: DatasetUploadURLResponse = {
      method: 'PUT', url: `https://my-bucket.s3.amazonaws.com/${key}?X-Amz-Signature=abc`,
      uri: 's3://server-computed-bucket/' + key, expires_at: '2026-01-01T00:00:00Z',
    };
    apiSpy.requestDatasetUploadURL.and.returnValue(of(urlResp));
    apiSpy.putUploadBytes.and.returnValue(progressThenResponse(100, 100, ''));
    apiSpy.registerDataset.and.returnValue(of({
      name: 'iris', version: 'v1', uri: 's3://server-computed-bucket/' + key,
      created_at: '2026-01-01T00:00:00Z', created_by: 'tester',
    }));

    component.submit();
    tick();

    expect(apiSpy.registerDataset).toHaveBeenCalledWith(jasmine.objectContaining({
      uri: 's3://server-computed-bucket/' + key,
    }));
  }));

  it('multipart upload: uploads every part, completes, then registers with the completed URI', fakeAsync(() => {
    const size = 10 * 1024 * 1024; // > PART_SIZE_BYTES (8 MiB) ⇒ 2 parts
    component.file = makeFile('big.bin', size);
    component.name = 'big';
    component.version = 'v1';

    const init: DatasetMultipartInitResponse = {
      token: 'tok',
      parts: [
        { part_number: 1, method: 'PUT', url: '/api/datasets/multipart-part?token=tok&part=1', expires_at: '2026-01-01T00:00:00Z' },
        { part_number: 2, method: 'PUT', url: '/api/datasets/multipart-part?token=tok&part=2', expires_at: '2026-01-01T00:00:00Z' },
      ],
    };
    apiSpy.initDatasetMultipartUpload.and.returnValue(of(init));
    apiSpy.putUploadBytes.and.callFake((url: string, _body: Blob) => {
      const part = url.includes('part=1') ? 1 : 2;
      return progressThenResponse(1, 1, JSON.stringify({ part_number: part, etag: `etag-${part}` }));
    });
    apiSpy.completeDatasetMultipartUpload.and.returnValue(of({ uri: 's3://b/datasets/big/v1/upload' }));
    apiSpy.registerDataset.and.returnValue(of({
      name: 'big', version: 'v1', uri: 's3://b/datasets/big/v1/upload',
      created_at: '2026-01-01T00:00:00Z', created_by: 'tester',
    }));

    component.submit();
    tick();

    expect(apiSpy.completeDatasetMultipartUpload).toHaveBeenCalledWith({
      token: 'tok',
      parts: [{ part_number: 1, etag: 'etag-1' }, { part_number: 2, etag: 'etag-2' }],
    });
    expect(apiSpy.registerDataset).toHaveBeenCalledWith(jasmine.objectContaining({ uri: 's3://b/datasets/big/v1/upload' }));
    expect(dialogRef.close).toHaveBeenCalled();
  }));

  it('multipart upload: a failed part can be retried on its own without re-uploading the others', fakeAsync(() => {
    const size = 10 * 1024 * 1024;
    component.file = makeFile('big.bin', size);
    component.name = 'big';
    component.version = 'v1';

    const init: DatasetMultipartInitResponse = {
      token: 'tok',
      parts: [
        { part_number: 1, method: 'PUT', url: '/api/datasets/multipart-part?token=tok&part=1', expires_at: '2026-01-01T00:00:00Z' },
        { part_number: 2, method: 'PUT', url: '/api/datasets/multipart-part?token=tok&part=2', expires_at: '2026-01-01T00:00:00Z' },
      ],
    };
    apiSpy.initDatasetMultipartUpload.and.returnValue(of(init));
    let part2Attempts = 0;
    apiSpy.putUploadBytes.and.callFake((url: string, _body: Blob) => {
      if (url.includes('part=1')) {
        return progressThenResponse(1, 1, JSON.stringify({ part_number: 1, etag: 'etag-1' }));
      }
      part2Attempts++;
      if (part2Attempts === 1) {
        return throwError(() => ({ message: 'network blip' }));
      }
      return progressThenResponse(1, 1, JSON.stringify({ part_number: 2, etag: 'etag-2' }));
    });

    component.submit();
    tick();

    expect(component.error).toBeTruthy();
    expect(component.parts.find(p => p.partNumber === 1)?.state).toBe('done');
    expect(component.parts.find(p => p.partNumber === 2)?.state).toBe('failed');
    expect(apiSpy.completeDatasetMultipartUpload).not.toHaveBeenCalled();

    component.retryPart(component.parts.find(p => p.partNumber === 2)!);
    tick();

    expect(part2Attempts).toBe(2);
    expect(component.parts.find(p => p.partNumber === 2)?.state).toBe('done');
  }));

  it('cancel while busy aborts the multipart session and closes without registering', fakeAsync(() => {
    const size = 10 * 1024 * 1024;
    component.file = makeFile('big.bin', size);
    component.name = 'big';
    component.version = 'v1';

    const init: DatasetMultipartInitResponse = {
      token: 'tok',
      parts: [
        { part_number: 1, method: 'PUT', url: '/api/datasets/multipart-part?token=tok&part=1', expires_at: '2026-01-01T00:00:00Z' },
        { part_number: 2, method: 'PUT', url: '/api/datasets/multipart-part?token=tok&part=2', expires_at: '2026-01-01T00:00:00Z' },
      ],
    };
    apiSpy.initDatasetMultipartUpload.and.returnValue(of(init));
    // First part "uploads" synchronously; cancel fires before the second.
    apiSpy.putUploadBytes.and.callFake((url: string, _body: Blob) => {
      if (url.includes('part=1')) {
        component.cancel();
        return progressThenResponse(1, 1, JSON.stringify({ part_number: 1, etag: 'etag-1' }));
      }
      return progressThenResponse(1, 1, JSON.stringify({ part_number: 2, etag: 'etag-2' }));
    });
    apiSpy.abortDatasetMultipartUpload.and.returnValue(of({ status: 'aborted' }));

    component.submit();
    tick();

    expect(apiSpy.abortDatasetMultipartUpload).toHaveBeenCalledWith({ token: 'tok' });
    expect(apiSpy.registerDataset).not.toHaveBeenCalled();
    expect(dialogRef.close).toHaveBeenCalledWith(undefined);
  }));

  it('cancel while idle just closes the dialog', () => {
    component.cancel();
    expect(dialogRef.close).toHaveBeenCalledWith(undefined);
    expect(apiSpy.abortDatasetMultipartUpload).not.toHaveBeenCalled();
  });

  it('surfaces tag parse errors and does not start the upload', () => {
    component.file = makeFile('x.csv', 100);
    component.name = 'iris'; component.version = 'v1';
    component.tagsRaw = 'badtag-without-colon';
    component.submit();
    expect(component.tagError).toContain('badtag-without-colon');
    expect(apiSpy.requestDatasetUploadURL).not.toHaveBeenCalled();
  });
});
