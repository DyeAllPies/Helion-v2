// src/app/core/interceptors/auth.interceptor.ts
//
// Functional HTTP interceptor (Angular 15+ style).
// Attaches Authorization: Bearer <token> to every outgoing HTTP request
// that targets this app's own origin. On 401 Unauthorized, clears the
// in-memory token and redirects to /login.

import { HttpInterceptorFn, HttpRequest, HttpHandlerFn, HttpErrorResponse } from '@angular/common/http';
import { inject } from '@angular/core';
import { catchError, throwError } from 'rxjs';
import { AuthService } from '../services/auth.service';

// isSameOrigin reports whether req targets this app's own coordinator,
// as opposed to a third-party URL the coordinator handed back (an S3
// presigned PUT URL — see the multipart/upload-url dataset endpoints).
// Relative URLs are always ours; absolute URLs only if they share our
// origin. Sending our bearer token to a presigned S3 URL would both
// leak the token to a third party and break the request's signature
// (S3 rejects PUTs carrying headers that weren't part of what was
// signed), so those requests must go out unauthenticated.
function isSameOrigin(url: string): boolean {
  if (!/^https?:\/\//i.test(url)) return true;
  return url.startsWith(window.location.origin);
}

export const authInterceptor: HttpInterceptorFn = (
  req: HttpRequest<unknown>,
  next: HttpHandlerFn
) => {
  const auth = inject(AuthService);
  const token = auth.token;
  const sameOrigin = isSameOrigin(req.url);

  const authedReq = (token && sameOrigin)
    ? req.clone({ setHeaders: { Authorization: `Bearer ${token}` } })
    : req;

  return next(authedReq).pipe(
    catchError((err: unknown) => {
      if (sameOrigin && err instanceof HttpErrorResponse && err.status === 401) {
        auth.onUnauthorized();
      }
      return throwError(() => err);
    })
  );
};
