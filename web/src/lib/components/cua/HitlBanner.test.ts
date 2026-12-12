import { render } from 'svelte/server';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cuaApi, type HitlApproval, type HitlMachineState } from '#lib/api/cua.js';
import QueryTestWrapper from '#lib/test-query-wrapper.svelte';
import HitlBanner from './HitlBanner.svelte';
import {
	activePendingApproval,
	hitlStatusLook,
	normalizeHitlNote,
	performHitlResume,
	performHitlTakeover
} from './hitl.js';

const PENDING_APPROVAL: HitlApproval = {
	id: 'ap-98765432-1111-4444-8888-000000000001',
	machine_id: 'm-cua-1',
	status: 'pending',
	reason: 'Complete the hardware MFA prompt before continuing checkout',
	console_url: '/machines/m-cua-1',
	created_at: '2026-12-12T03:00:00Z',
	resolved_at: null
};

const PAUSED_STATE: HitlMachineState = {
	paused: true,
	active_approval_id: PENDING_APPROVAL.id,
	verifier_locked: false,
	approvals: [PENDING_APPROVAL]
};

const IDLE_STATE: HitlMachineState = {
	paused: false,
	active_approval_id: null,
	verifier_locked: false,
	approvals: []
};

afterEach(() => {
	vi.restoreAllMocks();
});

describe('HitlBanner helpers & SSR render', () => {
	it('selects the active pending approval and maps HITL statuses to shape + label', () => {
		expect(activePendingApproval(IDLE_STATE)).toBeNull();
		expect(activePendingApproval(PAUSED_STATE)?.id).toBe(PENDING_APPROVAL.id);
		expect(hitlStatusLook('pending')).toEqual({
			tone: 'pause',
			shape: 'bars',
			label: 'Awaiting human'
		});
		expect(hitlStatusLook('pending', true)).toEqual({
			tone: 'busy',
			shape: 'bars',
			label: 'Operator in control'
		});
		expect(hitlStatusLook('approved').label).toBe('Approved');
		expect(hitlStatusLook('denied').tone).toBe('err');
		expect(normalizeHitlNote('   ')).toBeUndefined();
		expect(normalizeHitlNote('  MFA passed  ')).toBe('MFA passed');
	});

	it('renders nothing when there is no active pending HITL approval or verifier lock', () => {
		const { body } = render(QueryTestWrapper, {
			props: { component: HitlBanner, props: { machineId: 'm-cua-1', initialState: IDLE_STATE } }
		});
		expect(body.replace(/<!--[\s\S]*?-->/g, '').trim()).toBe('');
	});

	it('renders the takeover banner with StatusBadge, reason, summary, and action buttons', () => {
		const { body } = render(QueryTestWrapper, {
			props: {
				component: HitlBanner,
				props: {
					machineId: 'm-cua-1',
					machineName: 'win11-cua',
					initialState: PAUSED_STATE,
					actionSummary: 'Next step: submit payment form in Chrome'
				}
			}
		});
		expect(body).toContain('Awaiting human');
		expect(body).toContain('Automated input paused');
		expect(body).toContain('Complete the hardware MFA prompt before continuing checkout');
		expect(body).toContain('Next step: submit payment form in Chrome');
		expect(body).toContain('Take over');
		expect(body).toContain('Approve &amp; resume');
		expect(body).toContain('Deny &amp; resume');
	});

	it('renders a compact verifier notice when verifier_locked is true without a HITL approval', () => {
		const { body } = render(QueryTestWrapper, {
			props: {
				component: HitlBanner,
				props: {
					machineId: 'm-cua-1',
					initialState: { ...IDLE_STATE, paused: true, verifier_locked: true }
				}
			}
		});
		expect(body).toContain('Verifying');
		expect(body).toContain('Verifier runbook is running');
	});

	it('executes takeoverHitl and resumeHitl (approved and denied) with trimmed notes', async () => {
		const takeoverSpy = vi.spyOn(cuaApi, 'takeoverHitl').mockResolvedValue({ ...PENDING_APPROVAL });
		const resumeSpy = vi.spyOn(cuaApi, 'resumeHitl').mockImplementation((_m, _a, req) =>
			Promise.resolve({
				...PENDING_APPROVAL,
				status: req.approved ? 'approved' : 'denied',
				resolved_at: '2026-12-12T03:05:00Z',
				resolved_by: 'dana@example.com'
			})
		);
		const onTakeover = vi.fn();
		const onResolved = vi.fn();

		const taken = await performHitlTakeover('m-cua-1', PENDING_APPROVAL.id, onTakeover);
		expect(takeoverSpy).toHaveBeenCalledWith('m-cua-1', PENDING_APPROVAL.id);
		expect(onTakeover).toHaveBeenCalledWith(taken);

		const approved = await performHitlResume(
			'm-cua-1',
			PENDING_APPROVAL.id,
			true,
			'  Completed 2FA  ',
			onResolved
		);
		expect(resumeSpy).toHaveBeenCalledWith('m-cua-1', PENDING_APPROVAL.id, {
			approved: true,
			note: 'Completed 2FA'
		});
		expect(approved.status).toBe('approved');
		expect(onResolved).toHaveBeenCalledWith(approved);

		const denied = await performHitlResume('m-cua-1', PENDING_APPROVAL.id, false, '   ');
		expect(resumeSpy).toHaveBeenLastCalledWith('m-cua-1', PENDING_APPROVAL.id, {
			approved: false
		});
		expect(denied.status).toBe('denied');
	});
});
