// src/app/shell/shell.component.spec.ts
//
// The sidebar links to the admin-only Events and Audit pages for admins only.

import { TestBed } from '@angular/core/testing';
import { provideRouter } from '@angular/router';
import { BehaviorSubject } from 'rxjs';
import { ShellComponent } from './shell.component';
import { AuthService } from '../core/services/auth.service';

describe('ShellComponent', () => {
  function linkPaths(isAdmin: boolean): (string | null)[] {
    TestBed.configureTestingModule({
      imports: [ShellComponent],
      providers: [
        provideRouter([]),
        { provide: AuthService, useValue: { isAdmin$: new BehaviorSubject(isAdmin) } },
      ],
    });
    const fixture = TestBed.createComponent(ShellComponent);
    fixture.detectChanges();
    const links: NodeListOf<HTMLAnchorElement> =
      fixture.nativeElement.querySelectorAll('a.nav-link');
    return Array.from(links, a => a.getAttribute('href'));
  }

  it('shows a non-admin no Events or Audit link', () => {
    const paths = linkPaths(false);
    expect(paths).toContain('/nodes');
    expect(paths).not.toContain('/events');
    expect(paths).not.toContain('/audit');
  });

  it('shows an admin the Events and Audit links', () => {
    const paths = linkPaths(true);
    expect(paths).toContain('/events');
    expect(paths).toContain('/audit');
  });
});
