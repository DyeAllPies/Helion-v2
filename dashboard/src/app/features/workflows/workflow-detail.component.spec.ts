// src/app/features/workflows/workflow-detail.component.spec.ts
import { TestBed } from '@angular/core/testing';
import { ActivatedRoute, provideRouter } from '@angular/router';
import { of } from 'rxjs';

import { WorkflowDetailComponent } from './workflow-detail.component';
import { ApiService } from '../../core/services/api.service';
import { Workflow } from '../../shared/models';

describe('WorkflowDetailComponent', () => {
  it('draws a status edge on job cards', async () => {
    const statuses = ['completed', 'failed', 'timeout', 'lost', 'running', 'pending', 'dispatching'];
    const workflow = {
      id: 'wf-1',
      status: 'running',
      created_at: '2026-01-01T00:00:00Z',
      jobs: statuses.map(status => ({ name: status, command: 'true', job_status: status })),
    } as unknown as Workflow;

    await TestBed.configureTestingModule({
      imports: [WorkflowDetailComponent],
      providers: [
        provideRouter([]),
        { provide: ApiService, useValue: { getWorkflow: () => of(workflow) } },
        { provide: ActivatedRoute, useValue: { snapshot: { paramMap: { get: () => 'wf-1' } } } },
      ],
    }).compileComponents();

    const fixture = TestBed.createComponent(WorkflowDetailComponent);
    fixture.detectChanges();

    const el: HTMLElement = fixture.nativeElement;
    const edge = (status: string) => getComputedStyle(el.querySelector(`.job-card--${status}`)!);

    for (const status of statuses) {
      expect(edge(status).borderLeftWidth).withContext(status).toBe('3px');
    }
    expect(edge('failed').borderLeftColor).toBe('rgb(255, 82, 82)');
    expect(edge('failed').borderLeftColor).not.toBe(edge('completed').borderLeftColor);
  });
});
