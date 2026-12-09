// Agent queries and machine agent actions: call labd, follow the job, say how it went,
// and refresh the machine's agent when it's done.
import { createQuery } from '@tanstack/svelte-query';
import { agentApi } from '#lib/api/agent.js';
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MachineAgent } from '#lib/api/types/MachineAgent.js';
import { attempt } from './actions.js';
import { jobs } from './jobs.svelte.js';
import { keys, queryClient } from './query.js';

export const agentKeys = {
	profiles: ['agent-profiles'] as const,
	machine: (id: string) => ['machine-agent', id] as const
};

export function agentProfilesQuery() {
	return createQuery(() => ({
		queryKey: agentKeys.profiles,
		queryFn: ({ signal }) => agentApi.profiles(signal),
		staleTime: 60_000
	}));
}

export function machineAgentQuery(id: () => string, enabled: () => boolean = () => true) {
	return createQuery(() => ({
		queryKey: agentKeys.machine(id()),
		queryFn: ({ signal }) => agentApi.machineAgent(id(), signal),
		enabled: !!id() && enabled()
	}));
}

type M = Pick<Machine, 'id' | 'name'>;

function refreshAgent(m: M) {
	void queryClient.invalidateQueries({ queryKey: agentKeys.machine(m.id) });
	void queryClient.invalidateQueries({ queryKey: keys.machine(m.id) });
	void queryClient.invalidateQueries({ queryKey: keys.snapshots(m.id) });
}

/** `startOnFirstBoot`: register on the next boot (ONLYSTARTONBOOT=1), for a base image. */
export async function installAgent(
	m: M,
	profileId: string,
	profileName: string,
	startOnFirstBoot = false
): Promise<Job | undefined> {
	const failed = `Couldn’t install the agent on ${m.name}`;
	const again = () => void installAgent(m, profileId, profileName, startOnFirstBoot);
	const job = await attempt(
		() => agentApi.install(m.id, profileId, startOnFirstBoot),
		failed,
		again
	);
	if (job)
		jobs.track(job, {
			running: `Installing the agent on ${m.name}`,
			done: `Agent installed on ${m.name}`,
			doneBody: `With ${profileName}. The “before-agent” snapshot lets you go back to how it was.`,
			failed,
			retry: again,
			onDone: () => refreshAgent(m)
		});
	refreshAgent(m);
	return job;
}

export async function uninstallAgent(m: M): Promise<Job | undefined> {
	const failed = `Couldn’t remove the agent from ${m.name}`;
	const job = await attempt(
		() => agentApi.uninstall(m.id),
		failed,
		() => void uninstallAgent(m)
	);
	if (job)
		jobs.track(job, {
			running: `Removing the agent from ${m.name}`,
			done: `Agent removed from ${m.name}`,
			doneBody: 'It no longer reports to ControlUp.',
			failed,
			retry: () => void uninstallAgent(m),
			onDone: () => refreshAgent(m)
		});
	return job;
}

export async function checkAgent(m: M): Promise<Job | undefined> {
	const failed = `Couldn’t check the agent on ${m.name}`;
	const job = await attempt(
		() => agentApi.check(m.id),
		failed,
		() => void checkAgent(m)
	);
	if (job)
		jobs.track(job, {
			done: `Checked the agent on ${m.name}`,
			failed,
			retry: () => void checkAgent(m),
			onDone: () => refreshAgent(m)
		});
	return job;
}

export async function collectAgentLogs(m: M): Promise<Job | undefined> {
	const failed = `Couldn’t collect the agent logs from ${m.name}`;
	const job = await attempt(
		() => agentApi.collectLogs(m.id),
		failed,
		() => void collectAgentLogs(m)
	);
	if (job)
		jobs.track(job, {
			running: `Collecting agent logs from ${m.name}`,
			done: 'Agent logs collected',
			doneBody: `Download the zip from ${m.name}’s Agent tab.`,
			failed,
			retry: () => void collectAgentLogs(m),
			onDone: () => refreshAgent(m)
		});
	return job;
}

/** Tick or untick a guided step (or all of them); updates the cached agent from the answer. */
export async function setGuidedStep(
	m: M,
	profileId: string,
	index: number | 'all',
	done = true
): Promise<MachineAgent | undefined> {
	const r = await attempt(
		() =>
			index === 'all'
				? agentApi.guidedComplete(m.id, profileId)
				: agentApi.guidedStep(m.id, profileId, index, done),
		index === 'all' ? 'Couldn’t mark the steps done' : 'Couldn’t save that step'
	);
	if (r) {
		queryClient.setQueryData(agentKeys.machine(m.id), r);
		if (r.state === 'installed')
			void queryClient.invalidateQueries({ queryKey: keys.machine(m.id) });
	}
	return r;
}
