// src/app/app.routes.spec.ts
//
// The pages whose API is admin-only must sit behind adminGuard.

import { routes } from './app.routes';
import { adminGuard } from './core/guards/admin.guard';

describe('app routes', () => {
  const children = routes.find(r => r.path === '')?.children ?? [];

  for (const path of ['audit', 'events']) {
    it(`guards /${path} with adminGuard`, () => {
      const route = children.find(r => r.path === path);
      expect(route?.canActivate).toContain(adminGuard);
    });
  }
});
