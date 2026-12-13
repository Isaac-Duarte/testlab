// The key screens, shared by the golden screenshots (tests/screenshots.spec.ts) and the
// accessibility checks (tests/a11y.spec.ts). See README.md, "Screenshots and accessibility".
import type { Locator, Page } from '@playwright/test';
import { expect, loginAs, logout, type Seeded, type Who } from './support';

export const WIDTHS = [
	{ name: 'desktop', width: 1280, height: 800 },
	{ name: 'phone', width: 390, height: 844 }
] as const;

/** Logins in fixtures/long-values.json. */
export const LONG = {
	/** Member; owns the two long-named machines (one shared, one stopped). */
	owner:
		'maximiliane.alexandra.von-hohenzollern-sigmaringen@engineering.subsidiary-holdings.example.com',
	/** Admin; owns a private machine. */
	admin: 'bartholomew.okonkwo-fitzgerald.contractor@external-partners.example.com',
	/** Member who owns nothing: sees the shared machine read-only (notes as text). */
	viewer: 'priyanka.venkataraghavan-subramanian@qa-automation.example.com',
	/** Machine names: with dashes, and one long word with nowhere to break. */
	shared: 'ubuntu-2404-endpoint-agent-proxy-regression-01',
	unbroken: 'ubuntuserver2404endpointagentregressionsuite01',
	profile: 'Customer escalation repro: EMEA production tenant with proxy (2)'
} as const;

export interface Screen {
	/** File-name friendly: the golden is `<name>-<desktop|phone>-linux.png`. */
	name: string;
	fixture: 'default' | 'empty' | 'long-values' | 'base-images' | 'network' | 'custom-iso';
	who: Who | (string & {}) | null;
	/** Open the screen and wait until it shows what it should (data loaded). */
	open: (page: Page, seeded: Seeded) => Promise<void>;
	/** Parts that change between runs and can't be normalised as text (real disk usage). */
	mask?: (page: Page) => Locator[];
}

const h1 = (page: Page, name: string | RegExp) =>
	expect(page.getByRole('heading', { level: 1, name })).toBeVisible();

export const SCREENS: Screen[] = [
	{
		name: 'machines-team',
		fixture: 'default',
		who: 'member',
		// Member's own machines plus Olga's shared machine (private machines hidden).
		open: async (page) => {
			await page.goto('/?view=team');
			await expect(page.getByRole('article')).toHaveCount(3);
		}
	},
	{
		name: 'machines-empty',
		fixture: 'empty',
		who: 'member',
		open: async (page) => {
			await page.goto('/');
			await expect(page.getByRole('heading', { name: 'No machines yet' })).toBeVisible();
		}
	},
	{
		name: 'wizard-os',
		fixture: 'default',
		who: 'member',
		open: async (page) => {
			await page.goto('/machines/new');
			await expect(page.getByRole('radio', { name: /^Ubuntu Server/ })).toBeChecked();
			await expect(page.getByText('Your RAM quota')).toBeVisible();
		}
	},
	{
		name: 'wizard-size',
		fixture: 'default',
		who: 'member',
		open: async (page) => {
			await page.goto('/machines/new');
			await expect(page.getByRole('radio', { name: /^Ubuntu Server/ })).toBeChecked();
			await page.getByRole('button', { name: 'Next: size' }).click();
			await expect(page.getByRole('heading', { name: 'Choose a size' })).toBeVisible();
			await expect(page.getByRole('radio', { name: /^Medium/ })).toBeChecked();
		}
	},
	{
		name: 'machine-detail',
		fixture: 'default',
		who: 'member',
		open: async (page, seeded) => {
			await page.goto(`/machines/${seeded.machines['max-server']}`);
			await h1(page, 'max-server');
			await expect(page.getByText('Created in Testlab')).toBeVisible();
		}
	},
	{
		name: 'images',
		fixture: 'default',
		who: 'admin',
		open: async (page) => {
			await page.goto('/images');
			await h1(page, 'Images');
			await expect(page.getByRole('tablist', { name: 'Image library sections' })).toBeVisible();
			await expect(page.getByRole('region', { name: /^Ubuntu Server 24.04/ })).toBeVisible();
		}
	},
	{
		name: 'software',
		fixture: 'default',
		who: 'admin',
		open: async (page) => {
			await page.goto('/software');
			await h1(page, 'Software');
			await expect(page.getByRole('tablist', { name: 'Software sections' })).toBeVisible();
		}
	},
	{
		name: 'admin-nodes',
		fixture: 'default',
		who: 'admin',
		open: async (page) => {
			await page.goto('/admin/nodes');
			await h1(page, 'Compute nodes');
			await expect(page.getByRole('tablist', { name: 'Compute node sections' })).toBeVisible();
		}
	},
	{
		name: 'admin-nodes-updates',
		fixture: 'default',
		who: 'admin',
		open: async (page) => {
			await page.goto('/admin/nodes?tab=updates');
			await h1(page, 'Compute nodes');
			await expect(page.getByRole('tablist', { name: 'Compute node sections' })).toBeVisible();
			await expect(page.getByRole('heading', { name: 'Update policy' })).toBeVisible();
			await expect(page.getByRole('heading', { name: 'Hosted releases' })).toBeVisible();
		}
	},
	{
		name: 'settings-security',
		fixture: 'default',
		who: 'member',
		open: async (page) => {
			await page.goto('/settings/security');
			await h1(page, 'Security');
			await expect(page.getByRole('tablist', { name: 'Security sections' })).toBeVisible();
		}
	},
	{
		name: 'tokens',
		fixture: 'default',
		who: 'member',
		open: async (page) => {
			await page.goto('/tokens');
			await h1(page, 'API tokens');
			await expect(page.getByText('No API tokens yet.')).toBeVisible();
		}
	},
	{
		name: 'team',
		fixture: 'default',
		who: 'admin',
		open: async (page) => {
			await page.goto('/admin/team');
			await h1(page, 'Team');
			await expect(page.getByRole('tablist', { name: 'Team sections' })).toBeVisible();
			await expect(page.getByRole('table', { name: 'People and quotas' })).toBeVisible();
		}
	},
	{
		name: 'admin-system',
		fixture: 'default',
		who: 'admin',
		open: async (page) => {
			await page.goto('/admin/system');
			await h1(page, 'System');
			await expect(page.getByRole('tablist', { name: 'System sections' })).toBeVisible();
			const health = page.getByRole('region', { name: 'Control plane health' });
			await expect(health).toBeVisible();
			await expect(health.getByRole('listitem').first()).toBeVisible();
			// Normalise wall-clock uptime, live probe latencies, and host-specific disk chips.
			await health.evaluate((section) => {
				const it = document.createTreeWalker(section, NodeFilter.SHOW_TEXT);
				for (let n = it.nextNode(); n; n = it.nextNode()) {
					const t = n.nodeValue;
					if (!t) continue;
					const next = t
						.replace(/· up \d+[smhd](?: \d+[smh])?/g, '· up 1m')
						.replace(/^\s*\d+ ms\s*$/, '1 ms');
					if (next !== t) n.nodeValue = next;
				}
			});
			await page.getByRole('list', { name: 'Storage locations' }).evaluate((list) => {
				for (const chip of list.querySelectorAll('.chip')) chip.remove();
			});
		},
		// Real host disk usage under labd-e2e's temp directory shifts meter bar widths between runs.
		mask: (page) => [page.getByRole('list', { name: 'Storage locations' }).getByRole('meter')]
	},
	{
		name: 'help',
		fixture: 'default',
		who: 'member',
		open: async (page) => {
			await page.goto('/help');
			await h1(page, 'Help');
		}
	},
	{
		name: 'signed-out',
		fixture: 'default',
		who: null,
		open: async (page) => {
			await page.goto('/');
			await expect(page).toHaveURL('/login');
			await h1(page, 'Sign in');
		}
	},

	// Long, realistic values in every user-entered field (fixtures/long-values.json).
	{
		name: 'long-machines-team',
		fixture: 'long-values',
		who: LONG.owner,
		open: async (page) => {
			await page.goto('/?view=team');
			await expect(page.getByRole('article')).toHaveCount(2);
		}
	},
	{
		name: 'long-machine-detail',
		fixture: 'long-values',
		who: LONG.viewer,
		open: async (page, seeded) => {
			await page.goto(`/machines/${seeded.machines[LONG.shared]}`);
			await h1(page, LONG.shared);
			await expect(page.getByText(/^Repro for the proxy regression/)).toBeVisible();
		}
	},
	{
		name: 'long-machine-detail-unbroken',
		fixture: 'long-values',
		who: LONG.owner,
		open: async (page, seeded) => {
			await page.goto(`/machines/${seeded.machines[LONG.unbroken]}`);
			await h1(page, LONG.unbroken);
			await expect(page.getByText('Created in Testlab')).toBeVisible();
		}
	},
	{
		name: 'long-team',
		fixture: 'long-values',
		who: LONG.admin,
		open: async (page) => {
			await page.goto('/admin/team');
			await h1(page, 'Team');
			await expect(page.getByRole('tablist', { name: 'Team sections' })).toBeVisible();
			await expect(page.getByRole('table', { name: 'People and quotas' })).toBeVisible();
		}
	},
	// Base images made from machines (fixtures/base-images.json).
	{
		name: 'images-custom',
		fixture: 'base-images',
		who: 'member',
		open: async (page) => {
			await page.goto('/images?tab=custom');
			await h1(page, 'Images');
			await expect(
				page
					.getByRole('region', { name: 'Made from machines' })
					.getByText('Win11 with Office', { exact: true })
			).toBeVisible();
		}
	},
	{
		name: 'make-image-dialog',
		fixture: 'base-images',
		who: 'member',
		open: async (page, seeded) => {
			await page.goto(`/machines/${seeded.machines['max-win']}`);
			await h1(page, 'max-win');
			await page.getByRole('button', { name: 'More actions' }).click();
			await page.getByRole('menuitem', { name: /Make base image…/ }).click();
			await expect(
				page
					.getByRole('dialog', { name: 'Make a base image from max-win' })
					.getByLabel('Image name')
			).toHaveValue('max-win image');
		}
	},
	{
		name: 'wizard-base-image',
		fixture: 'base-images',
		who: 'olga',
		open: async (page) => {
			await page.goto('/machines/new');
			await page.getByRole('radio', { name: /^Windows 11/ }).click();
			await page
				.getByRole('radiogroup', { name: 'Start from' })
				.getByRole('radio', { name: /^Win11 with Office/ })
				.click();
			await expect(
				page
					.getByRole('radiogroup', { name: 'Start from' })
					.getByRole('radio', { name: /^Win11 with Office/ })
			).toBeChecked();
		}
	},
	{
		// Network condition badges on the cards.
		name: 'machines-network',
		fixture: 'network',
		who: 'member',
		open: async (page) => {
			await page.goto('/');
			await expect(page.getByTestId('net-badge')).toHaveCount(3);
		}
	},
	{
		// Machine page's Network section, changing to custom values.
		name: 'machine-network-edit',
		fixture: 'network',
		who: 'member',
		open: async (page, seeded) => {
			await page.goto(`/machines/${seeded.machines['max-slow']}`);
			await h1(page, 'max-slow');
			const net = page.getByRole('region', { name: 'Network' });
			await net.getByRole('button', { name: 'Change network…' }).click();
			await net.getByLabel('Network condition').selectOption({ label: 'Custom…' });
			await expect(net.getByLabel('Latency (ms)')).toHaveValue('200');
		}
	},
	{
		// Batch creation (several at once), on Review and name.
		name: 'wizard-batch',
		fixture: 'network',
		who: 'member',
		open: async (page) => {
			await page.goto('/machines/new');
			await page.getByRole('button', { name: 'Next: size' }).click();
			await page.getByRole('radio', { name: /^Small/ }).click();
			await page.getByRole('button', { name: 'Next: software' }).click();
			await page.getByRole('button', { name: 'Next: review and name' }).click();
			await page.getByLabel('Machine name').fill('agent');
			await page.getByLabel('How many').fill('2');
			await expect(page.getByText('Creates agent-1 to agent-2.')).toBeVisible();
		}
	},
	// Custom ISOs, Boot from ISO wizard, and ISO-booted machine detail (fixtures/custom-iso.json).
	{
		name: 'images-isos',
		fixture: 'custom-iso',
		who: 'admin',
		open: async (page) => {
			await page.goto('/images?tab=isos');
			await h1(page, 'Images');
			await expect(
				page
					.getByRole('region', { name: 'Custom ISOs' })
					.getByText('Fedora Workstation 42', { exact: true })
			).toBeVisible();
		}
	},
	{
		name: 'wizard-iso',
		fixture: 'custom-iso',
		who: 'member',
		open: async (page) => {
			await page.goto('/machines/new');
			await page
				.getByRole('group', { name: 'Machine source' })
				.getByRole('button', { name: /^Boot from ISO/ })
				.click();
			await expect(page.getByRole('radio', { name: /^Fedora Workstation 42/ })).toBeChecked();
			await page.getByRole('button', { name: 'Hardware & boot options' }).click();
			await expect(page.getByRole('group', { name: 'Disk bus' })).toBeVisible();
			await page.getByLabel('Enable emulated TPM 2.0').scrollIntoViewIfNeeded();
		}
	},
	{
		name: 'machine-detail-iso',
		fixture: 'custom-iso',
		who: 'member',
		open: async (page, seeded) => {
			await page.goto(`/machines/${seeded.machines['max-fedora']}`);
			await h1(page, 'max-fedora');
			await expect(page.getByRole('region', { name: 'Optical drive' })).toBeVisible();
			await expect(page.getByText(/Installing from Fedora Workstation 42/)).toBeVisible();
		}
	}
];

/** Sign in as the screen's user (or nobody) before opening it. */
export async function signIn(page: Page, who: Screen['who']): Promise<void> {
	if (who) await loginAs(page, who);
	else await logout(page);
}

/**
 * Replace text that differs between runs with fixed text of the same shape, in the page and
 * in everything the app renders later (a MutationObserver keeps doing it). Call before the
 * first navigation. Times: labd stamps with the real clock. Host names and IPs: a random
 * suffix (the IP is derived from the host name). Paths: labd-e2e's temp folder. Free space:
 * the real disk under that folder.
 */
export async function normaliseVaryingText(page: Page): Promise<void> {
	await page.addInitScript(() => {
		const rules: [RegExp, string | ((...m: string[]) => string)][] = [
			// "Today 01:24", "Yesterday 23:59", "7 Dec 2026, 17:40", "Today 01:24:26", "7 Dec 17:40:22"
			[
				/\b(?:Today|Yesterday|\d{1,2} [A-Z][a-z]{2}(?: \d{4})?,?) \d{2}:\d{2}(:\d{2})?/g,
				(_m: string, sec?: string) => (sec ? 'Today 12:00:00' : 'Today 12:00')
			],
			[/\b(?:just now|\d+ min ago|\d+ hours? ago|\d+ days? ago)/g, 'just now'],
			[/\b192\.168\.\d{1,3}\.\d{1,3}\b/g, '192.168.122.10'],
			// tl-<user>-<name>-<4 hex from the id>; keep the length so wrapping doesn't change.
			[/(\btl-[a-z0-9-]+-)[0-9a-f]{4}\b/g, (_m: string, head: string) => `${head}0000`],
			[/\S*labd-e2e-[^/\s]+\/state-\d+/g, '/tmp/labd-e2e-XXXXXX/state-1'],
			[/\b\d+(?:\.\d+)? [KMGT]?B free of \d+(?:\.\d+)? [KMGT]?B\b/g, '20 GB free of 40 GB'],
			[/\bv\d+\.\d+\.\d+\b/g, 'v0.1.0']
		];
		const fix = (node: Node) => {
			const t = node.nodeValue;
			if (!t) return;
			let out = t;
			for (const [re, to] of rules)
				out = typeof to === 'string' ? out.replace(re, to) : out.replace(re, to);
			if (out !== t) node.nodeValue = out;
		};
		const walk = (root: Node) => {
			if (root.nodeType === Node.TEXT_NODE) return fix(root);
			const it = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
			for (let n = it.nextNode(); n; n = it.nextNode()) fix(n);
		};
		new MutationObserver((records) => {
			for (const r of records) {
				if (r.type === 'characterData') fix(r.target);
				else r.addedNodes.forEach(walk);
			}
		}).observe(document, { subtree: true, childList: true, characterData: true });
	});
}

/** Use the light theme from the first paint (the app remembers the choice in localStorage). */
export async function useLightTheme(page: Page): Promise<void> {
	await page.addInitScript(() => localStorage.setItem('testlab-theme', 'light'));
}

/** Fonts loaded, nothing busy: ready for a screenshot or an axe run. */
export async function settled(page: Page): Promise<void> {
	await page.evaluate(() => document.fonts.ready.then(() => undefined));
	await expect(page.locator('[aria-busy="true"]')).toHaveCount(0);
}
