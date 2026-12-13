import { describe, expect, it } from 'vitest';
import {
	buildInstallBinaryCommand,
	buildNodeSetupMarkdown,
	buildNodeSetupSteps,
	defaultDistroForProvider,
	getNodeSetupRecipe,
	INSTALL_NODE_SCRIPT_PATH,
	NODE_SETUP_DISTRO_OPTIONS,
	NODE_SETUP_RECIPES,
	splitInlineCode,
	type NodeSetupDistroId
} from './node-setup-guide.js';

describe('node setup guide recipes', () => {
	it('covers all major Linux distros and macOS with verified doctor packages', () => {
		const ids = NODE_SETUP_RECIPES.map((r) => r.id);
		expect(ids).toEqual(['ubuntu-debian', 'fedora-rhel', 'arch', 'opensuse', 'macos']);
		expect(NODE_SETUP_DISTRO_OPTIONS.map((o) => o.value)).toEqual(ids);

		for (const recipe of NODE_SETUP_RECIPES) {
			expect(recipe.packagesCommand).toContain('minisign');
			expect(recipe.verifyCommand).toContain('lab-node doctor');
			expect(recipe.notes.length).toBeGreaterThanOrEqual(2);
			if (recipe.provider === 'libvirt') {
				expect(recipe.usesSudo).toBe(true);
				expect(recipe.packagesCommand).toContain('swtpm');
				expect(recipe.packagesCommand).toContain('xorriso');
				expect(recipe.postInstallCommand).toContain('libvirtd.service');
				expect(recipe.postInstallCommand).toContain('net-autostart default');
				expect(recipe.postInstallCommand).toContain('usermod -aG kvm,libvirt');
				expect(recipe.verifyCommand).toBe('sudo lab-node doctor');
			} else {
				expect(recipe.usesSudo).toBe(false);
				expect(recipe.packagesCommand).toContain('cirruslabs/cli/tart');
				expect(recipe.postInstallCommand).toContain('pmset -c sleep 0');
				expect(recipe.postInstallCommand).toContain('tart pull');
				expect(recipe.verifyCommand).toBe('lab-node doctor');
			}
		}
	});

	it('includes accurate distro-specific package names', () => {
		expect(getNodeSetupRecipe('ubuntu-debian').packagesCommand).toContain('qemu-utils');
		expect(getNodeSetupRecipe('ubuntu-debian').packagesCommand).toContain('ovmf');
		expect(getNodeSetupRecipe('ubuntu-debian').packagesCommand).toContain('iproute2');

		expect(getNodeSetupRecipe('fedora-rhel').packagesCommand).toContain('qemu-img');
		expect(getNodeSetupRecipe('fedora-rhel').packagesCommand).toContain('edk2-ovmf');
		expect(getNodeSetupRecipe('fedora-rhel').packagesCommand).toMatch(/\biproute\b/);

		expect(getNodeSetupRecipe('arch').packagesCommand).toContain('qemu-base');
		expect(getNodeSetupRecipe('arch').packagesCommand).toContain('dnsmasq');
		expect(getNodeSetupRecipe('arch').packagesCommand).toContain('edk2-ovmf');

		expect(getNodeSetupRecipe('opensuse').packagesCommand).toContain('qemu-tools');
		expect(getNodeSetupRecipe('opensuse').packagesCommand).toContain('qemu-ovmf-x86_64');
		expect(getNodeSetupRecipe('opensuse').packagesCommand).toContain('zypper');
	});

	it('picks sensible default distros when provider filter changes', () => {
		expect(defaultDistroForProvider('tart', 'ubuntu-debian')).toBe('macos');
		expect(defaultDistroForProvider('libvirt', 'macos')).toBe('ubuntu-debian');
		expect(defaultDistroForProvider('libvirt', 'arch')).toBe('arch');
		expect(defaultDistroForProvider('', 'fedora-rhel')).toBe('fedora-rhel');
		expect(defaultDistroForProvider('')).toBe('ubuntu-debian');
	});

	it('fetches install-node.sh from the controller without requiring a repo checkout', () => {
		expect(buildInstallBinaryCommand('ubuntu-debian', 'https://lab.example.com/')).toBe(
			[
				'curl -fsSL https://lab.example.com/api/node/install-node.sh -o install-node.sh && \\',
				'  chmod +x install-node.sh && \\',
				"  printf '%s\\n' '<join-token>' | sudo ./install-node.sh --server-url https://lab.example.com --token-stdin"
			].join('\n')
		);
		expect(buildInstallBinaryCommand('macos', 'https://lab.example.com/')).toBe(
			[
				'curl -fsSL https://lab.example.com/api/node/install-node.sh -o install-node.sh && \\',
				'  chmod +x install-node.sh && \\',
				"  printf '%s\\n' '<join-token>' | ./install-node.sh --install-dir /opt/homebrew/bin --server-url https://lab.example.com --token-stdin"
			].join('\n')
		);
		expect(buildInstallBinaryCommand('arch')).toBe(
			[
				'curl -fsSL https://testlab.example.com/api/node/install-node.sh -o install-node.sh && \\',
				'  chmod +x install-node.sh && \\',
				"  printf '%s\\n' '<join-token>' | sudo ./install-node.sh --server-url https://testlab.example.com --token-stdin"
			].join('\n')
		);
	});

	it('builds 4 ordered steps and complete Markdown guides for every distro', () => {
		const allIds: NodeSetupDistroId[] = [
			'ubuntu-debian',
			'fedora-rhel',
			'arch',
			'opensuse',
			'macos'
		];
		for (const id of allIds) {
			const steps = buildNodeSetupSteps(id, { serverUrl: 'https://lab.internal/' });
			expect(steps.map((s) => s.id)).toEqual(['packages', 'host-setup', 'install', 'verify']);
			expect(steps[2]?.command).toContain(
				`https://lab.internal${INSTALL_NODE_SCRIPT_PATH} -o install-node.sh`
			);
			expect(steps[2]?.command).toContain('--server-url https://lab.internal');
			expect(steps[2]?.command).not.toContain('deploy/install-node.sh');
			expect(steps[2]?.downloadHref).toBe(INSTALL_NODE_SCRIPT_PATH);
			expect(steps[2]?.downloadFilename).toBe('install-node.sh');

			const md = buildNodeSetupMarkdown(id, { serverUrl: 'https://lab.internal/' });
			expect(md).toContain(`# Testlab compute node setup — ${getNodeSetupRecipe(id).label}`);
			expect(md).toContain('## 1. Install packages');
			expect(md).toContain('## 4. Verify host readiness');
			expect(md).toContain('## 5. Join the node');
			expect(md).toContain('--token-stdin');
			expect(md).toContain('## Notes');
		}
	});

	it('embeds an explicit joinCommand in Markdown when supplied', () => {
		const md = buildNodeSetupMarkdown('macos', {
			serverUrl: 'https://lab.internal',
			joinCommand: 'lab-node join https://lab.internal --token labjoin_test'
		});
		expect(md).toContain('lab-node join https://lab.internal --token labjoin_test');
		expect(md).not.toContain('<join-token>');
	});

	it('splits backtick-wrapped tokens into inline code segments safely', () => {
		expect(splitInlineCode('Run `sudo lab-node doctor` on `virbr0`.')).toEqual([
			{ code: false, text: 'Run ' },
			{ code: true, text: 'sudo lab-node doctor' },
			{ code: false, text: ' on ' },
			{ code: true, text: 'virbr0' },
			{ code: false, text: '.' }
		]);
		expect(splitInlineCode('Plain text only')).toEqual([{ code: false, text: 'Plain text only' }]);
	});
});
