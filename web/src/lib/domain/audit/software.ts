import { artifactDetails, methodsText, str } from './formatters.js';
import type { AuditContext, AuditLine } from './types.js';

export function describeSoftwareAudit({
	entry: a,
	detail: d,
	name
}: AuditContext): AuditLine | null {
	switch (a.action) {
		case 'agent_profile.create':
			return {
				what: 'Created agent profile',
				on: str(d.name),
				details: methodsText(d),
				group: 'admin',
				tone: 'admin'
			};
		case 'agent_profile.update': {
			const parts: string[] = [];
			if (d.renamed) parts.push('renamed');
			if (d.tenant_changed) parts.push('tenant changed');
			if (d.code_changed) parts.push('registration code changed');
			if (d.group !== null && d.group !== undefined) parts.push('device group changed');
			if (
				(d.proxy !== null && d.proxy !== undefined) ||
				(d.proxy_test_ip !== null && d.proxy_test_ip !== undefined)
			)
				parts.push('proxy changed');
			const methods = methodsText(d);
			if (methods) parts.push(methods);
			return {
				what: 'Changed agent profile',
				on: str(d.name),
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'agent_profile.delete':
			return {
				what: 'Deleted agent profile',
				on: str(d.name),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'agent_profile.reveal_code':
			return {
				what: 'Showed a registration code',
				on: str(d.name),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'agent_profile.upload_installer':
		case 'agent_profile.download_installer':
			return {
				what:
					a.action === 'agent_profile.upload_installer'
						? 'Uploaded an agent installer'
						: 'Downloaded the latest agent installer',
				on: str(d.name),
				details: artifactDetails(d),
				group: 'admin',
				tone: 'admin'
			};
		case 'agent.install':
			return {
				what: 'Started installing the agent',
				on: name,
				details: d.start_on_first_boot ? 'Starts on first boot' : '',
				group: 'machines',
				tone: 'ok'
			};
		case 'agent.uninstall':
			return {
				what: 'Removed the agent',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'agent.check':
			return {
				what: 'Checked the agent',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'agent.collect_logs':
			return {
				what: 'Collected agent logs',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'agent.guided_complete':
			return {
				what: 'Finished the guided agent steps',
				on: name,
				details: '',
				group: 'machines',
				tone: 'ok'
			};
		case 'pack.create':
			return {
				what: 'Created software pack',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.import':
			return {
				what: 'Imported software pack',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.update':
			return {
				what: 'Updated software pack',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.delete':
			return {
				what: 'Deleted software pack',
				on: str(d.name) || str(d.slug),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.sync':
			return {
				what: 'Synced packs from packs_dir',
				on: 'Software packs',
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.artifact_upload':
		case 'pack.artifact_download':
			return {
				what:
					a.action === 'pack.artifact_upload'
						? 'Uploaded a pack artifact'
						: 'Downloaded a pack artifact',
				on: str(d.pack_slug) || str(d.name),
				details: artifactDetails(d),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.create':
			return {
				what: 'Created pack profile',
				on: str(d.name),
				details: str(d.pack_slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.update':
			return {
				what: 'Updated pack profile',
				on: str(d.name),
				details: str(d.pack_slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.delete':
			return {
				what: 'Deleted pack profile',
				on: str(d.name),
				details: str(d.pack_slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.reveal_secret':
			return {
				what: 'Revealed a pack profile secret',
				on: str(d.name),
				details: str(d.key),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.artifact_upload':
		case 'pack_profile.artifact_download':
			return {
				what:
					a.action === 'pack_profile.artifact_upload'
						? 'Uploaded a profile artifact'
						: 'Downloaded a profile artifact',
				on: str(d.name),
				details: artifactDetails(d),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.install':
			return {
				what: 'Installed software pack',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'ok'
			};
		case 'pack.uninstall':
			return {
				what: 'Uninstalled software pack',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.check':
			return {
				what: 'Checked software pack health',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.logs':
			return {
				what: 'Collected software pack logs',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.action':
			return {
				what: 'Ran software pack action',
				on: name,
				details: [str(d.pack_slug), str(d.action)].filter(Boolean).join(': '),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.guided_step':
			return {
				what: 'Updated guided checklist step',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.guided_complete':
			return {
				what: 'Completed guided software install',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'ok'
			};
		case 'runbook.create':
			return {
				what: 'Created runbook script',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.import':
			return {
				what: 'Imported runbook script',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.update':
			return {
				what: 'Updated runbook script',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.delete':
			return {
				what: 'Deleted runbook script',
				on: str(d.name) || str(d.slug),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.run':
			return {
				what: 'Ran runbook script',
				on: name,
				details: str(d.runbook_slug) || str(d.slug),
				group: 'machines',
				tone: 'neutral'
			};
		default:
			return null;
	}
}
