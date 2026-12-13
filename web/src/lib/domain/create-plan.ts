// The steps of creating a machine. labd reports them on the create job (`steps`,
// `step_index`); before there is a job (the wizard's review step) we show the same plan.
import type { Job } from '#lib/api/types/Job.js';
import type { OsChoice } from './catalog.js';

export interface PlanStep {
	label: string;
	/** One line under the current step. */
	help: string;
	/** For "Testlab copies the image, starts it, then ...". */
	does: string;
}

type Choice = Pick<OsChoice, 'kind' | 'name'> | undefined;

/** labd's step labels (labd/src/services/machines/jobs.rs `create_steps`), with our words for them. */
function known(choice: Choice): Record<string, Omit<PlanStep, 'label'>> {
	const sys = choice?.name ?? 'system';
	return {
		'Creating blank disk': {
			help: 'Creates a blank virtual disk and attaches the installer ISO.',
			does: 'creates a blank disk and attaches the ISO'
		},
		'Copying the image': {
			help: `Copies the ${sys} image from the image library.`,
			does: `copies the ${sys} image`
		},
		'Starting the machine': { help: 'Turns it on for the first time.', does: 'starts it' },
		'Waiting for Windows to finish setting up': {
			help: 'Windows finishes setup and restarts once. The slow part: several minutes with no visible progress.',
			does: 'waits for Windows to finish setting up'
		},
		'Waiting for the first boot to finish': {
			help: 'First boot and initial setup.',
			does: 'waits for the first boot to finish'
		},
		'Taking the clean snapshot': {
			help: 'Saves the fresh machine so you can reset to it.',
			does: 'takes the clean snapshot'
		}
	};
}

/** The labels labd will use for this choice (mirrors `create_steps`). */
export function expectedSteps(choice: Choice, clean: boolean, isoBoot = false): string[] {
	if (isoBoot) {
		return ['Creating blank disk', 'Starting the machine'];
	}
	const steps = [
		'Copying the image',
		'Starting the machine',
		choice?.kind === 'win'
			? 'Waiting for Windows to finish setting up'
			: 'Waiting for the first boot to finish'
	];
	if (clean) {
		steps.push('Taking the clean snapshot');
	}
	return steps;
}

/** The plan: the job's own steps when it has them, else what labd will do. */
export function createPlan(
	choice: Choice,
	clean: boolean,
	job?: Pick<Job, 'steps'>,
	isoBoot = false
): PlanStep[] {
	const words = known(choice);
	const labels = job?.steps?.length ? job.steps : expectedSteps(choice, clean, isoBoot);
	return labels.map((label) => ({
		label,
		...(words[label] ?? { help: '', does: label.charAt(0).toLowerCase() + label.slice(1) })
	}));
}

/** Index of the current step; the step count once the job succeeded (everything done). */
export function planIndex(
	job: Pick<Job, 'state' | 'step_index' | 'steps'> | undefined,
	count: number
): number {
	if (!job) return 0;
	if (job.state === 'succeeded') return count;
	return Math.min(job.step_index ?? 0, Math.max(count - 1, 0));
}

/** "copies the image, starts it, then takes the clean snapshot". */
export function planSentence(plan: PlanStep[]): string {
	const verbs = plan.map((p) => p.does);
	return verbs.length > 1
		? `${verbs.slice(0, -1).join(', ')}, then ${verbs[verbs.length - 1]}`
		: (verbs[0] ?? '');
}
