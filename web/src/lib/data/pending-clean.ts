// "Take the clean snapshot" from the wizard. labd doesn't take it yet (proposed:
// CreateMachineRequest.take_clean_snapshot), so this tab takes it when the create job
// succeeds. The set is kept in sessionStorage so a reload of the same tab still shows the step.
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import { takeSnapshot } from './actions.js';

const KEY = 'testlab-clean-after-create';

function load(): Set<string> {
	try {
		return new Set(JSON.parse(sessionStorage.getItem(KEY) ?? '[]') as string[]);
	} catch {
		return new Set();
	}
}

function save(s: Set<string>) {
	try {
		sessionStorage.setItem(KEY, JSON.stringify([...s]));
	} catch {
		// Private mode etc.: the step just isn't shown after a reload.
	}
}

export const cleanAfterCreate = {
	has(id: string): boolean {
		return typeof sessionStorage !== 'undefined' && load().has(id);
	},
	add(id: string) {
		const s = load();
		s.add(id);
		save(s);
	},
	remove(id: string) {
		const s = load();
		s.delete(id);
		save(s);
	}
};

export const CLEAN_DESCRIPTION = 'Right after Testlab set it up, before the agent and your changes';

/** Called when a create job this tab started finishes. */
export async function afterCreate(job: Job, m: Pick<Machine, 'id' | 'name' | 'agent_installed'>) {
	if (!cleanAfterCreate.has(m.id)) return;
	cleanAfterCreate.remove(m.id);
	if (job.state === 'succeeded') await takeSnapshot(m as Machine, 'clean', CLEAN_DESCRIPTION);
}
