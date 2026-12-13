import { fileSize } from '../images.js';
import { duration, str } from './formatters.js';
import type { AuditContext, AuditLine } from './types.js';

export function describeImageAudit({ entry: a, detail: d, name }: AuditContext): AuditLine | null {
	switch (a.action) {
		case 'image.create_from_machine':
			return {
				what: 'Started making a base image',
				on: name,
				details: str(d.image_name) ? `“${str(d.image_name)}”` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'image.create_from_machine.done':
			return {
				what: 'Made a base image',
				on: str(d.name) || str(a.target_id),
				details: str(d.machine) ? `From ${str(d.machine)}` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'image.update':
			return {
				what: 'Renamed or described a base image',
				on: str(d.name) || str(a.target_id),
				details: str(d.was) && str(d.was) !== str(d.name) ? `Was ${str(d.was)}` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'image.download':
			return {
				what: 'Started downloading an image',
				on: str(a.target_id),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.register':
			return {
				what: 'Added an image file from the host',
				on: str(d.name) || str(a.target_id),
				details: str(d.path),
				group: 'admin',
				tone: 'admin'
			};
		case 'image.iso.upload': {
			const bytes = typeof d.size_bytes === 'number' ? fileSize(d.size_bytes) : '';
			return {
				what: 'Uploaded an ISO image',
				on: str(d.name) || str(a.target_id),
				details: bytes || str(d.path),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'image.build':
			return {
				what: 'Started building a base image',
				on: str(a.target_id),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.build.console.open': {
			const parts = [
				str(d.protocol).toUpperCase(),
				d.read_only ? (d.joined ? 'read-only (joined)' : 'read-only') : 'interactive'
			].filter(Boolean);
			return {
				what: d.read_only ? 'Watched a base image build' : 'Opened a base image build screen',
				on: str(d.vm_name) || str(a.target_id),
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'image.build.console.close': {
			const parts = [
				duration(d.duration_secs) ? `After ${duration(d.duration_secs)}` : '',
				str(d.reason)
			].filter(Boolean);
			return {
				what: 'Closed a base image build screen',
				on: str(d.vm_name) || str(a.target_id),
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'image.backup':
			return {
				what: 'Backed up a base image',
				on: str(d.name) || str(a.target_id),
				details: str(d.path) ? `To ${str(d.path)}` : '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.restore':
			return {
				what: 'Restored a base image from a backup',
				on: str(d.name) || str(a.target_id),
				details: str(d.from) ? `From ${str(d.from)}` : '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.delete':
			return {
				what: 'Deleted an image',
				on: str(d.name) || str(a.target_id),
				details: str(d.path),
				group: 'admin',
				tone: 'admin'
			};
		default:
			return null;
	}
}
