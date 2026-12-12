// Links into the docs site (docs-site/, served by labd under /docs/, not by the SPA).
// docs.test.ts checks every page here exists in docs-site/src/content/docs.

export const DOCS = {
	home: '',
	quickStart: 'quick-start/',
	create: 'machines/create/',
	sizes: 'machines/create/#sizes',
	console: 'machines/console/',
	snapshots: 'machines/snapshots/',
	sharing: 'machines/sharing/',
	lifecycle: 'machines/lifecycle/',
	network: 'machines/network/',
	batch: 'machines/network/#batch',
	archive: 'machines/archive/',
	images: 'images/catalog/',
	registerIso: 'images/register-iso/',
	fromMachine: 'images/from-machine/',
	packsInstall: 'packs/install/',
	packsProfiles: 'packs/profiles/',
	packsRunbooks: 'packs/runbooks/',
	nodes: 'admin/nodes/',
	capacity: 'admin/capacity/',
	cleanup: 'admin/cleanup/',
	storage: 'admin/storage/',
	troubleshooting: 'admin/troubleshooting/',
	labctl: 'reference/labctl/'
} as const;

export type DocPage = keyof typeof DOCS;

export function docsUrl(page: DocPage): string {
	return `/docs/${DOCS[page]}`;
}
