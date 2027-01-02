// src/app/features/events/event-feed.component.spec.ts
import { TestBed } from '@angular/core/testing';
import { from } from 'rxjs';

import { EventFeedComponent } from './event-feed.component';
import { WebSocketService } from '../../core/services/websocket.service';
import { EventFrame } from '../../shared/models';

describe('EventFeedComponent', () => {
  it('draws a category edge on every event row', async () => {
    const categories = ['job', 'node', 'workflow'];
    const events = categories.map(category => ({
      id: `ev-${category}`,
      type: `${category}.completed`,
      timestamp: '2026-01-01T00:00:00Z',
    }) as unknown as EventFrame);

    await TestBed.configureTestingModule({
      imports: [EventFeedComponent],
      providers: [{ provide: WebSocketService, useValue: { events: () => from(events) } }],
    }).compileComponents();

    const fixture = TestBed.createComponent(EventFeedComponent);
    fixture.detectChanges();

    const el: HTMLElement = fixture.nativeElement;

    for (const category of categories) {
      const row = el.querySelector(`.event-row--${category}`)!;
      expect(getComputedStyle(row).borderLeftWidth).withContext(category).toBe('3px');
    }
  });
});
