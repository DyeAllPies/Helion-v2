// src/app/app.routes.spec.ts
//
// The pages whose API is admin-only must sit behind adminGuard, and every lazy
// route must resolve to a component.

import { reflectComponentType, Type } from '@angular/core';
import { Route, Routes } from '@angular/router';
import { routes } from './app.routes';
import { adminGuard } from './core/guards/admin.guard';

/** Every route with a loadComponent, at any depth, keyed by its full path. */
function lazyRoutes(list: Routes, parent = ''): { path: string; route: Route }[] {
  return list.flatMap(route => {
    const path = [parent, route.path].filter(Boolean).join('/');
    const own = route.loadComponent ? [{ path, route }] : [];
    return [...own, ...lazyRoutes(route.children ?? [], path)];
  });
}

describe('app routes', () => {
  const children = routes.find(r => r.path === '')?.children ?? [];

  for (const path of ['audit', 'events']) {
    it(`guards /${path} with adminGuard`, () => {
      const route = children.find(r => r.path === path);
      expect(route?.canActivate).toContain(adminGuard);
    });
  }

  const lazy = lazyRoutes(routes);

  it('finds the lazy routes at every depth', () => {
    const paths = lazy.map(l => l.path);
    expect(paths).not.toEqual([]);
    expect(paths).toEqual(jasmine.arrayContaining(['audit', 'events', 'submit/dag-builder']));
  });

  for (const { path, route } of lazy) {
    it(`loads a component for /${path}`, async () => {
      const loaded = await route.loadComponent!();
      expect(reflectComponentType(loaded as Type<unknown>)).not.toBeNull();
    });
  }
});
