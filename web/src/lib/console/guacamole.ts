// guacamole-common-js 1.5.0's ESM build has a single default export (the `Guacamole`
// namespace object), while @types/guacamole-common-js describes named exports. Import the
// module namespace for the types and take the runtime object from `default`.
// (1.6.0 on npm ships no dist/ files, hence the pinned 1.5.0; it speaks protocol 1.5.0,
// which is what guacd 1.6.0 announces too.)
import * as ns from 'guacamole-common-js';

const Guacamole = (ns as unknown as { default: typeof ns }).default;

export default Guacamole;
export type { Client, Mouse, Status } from 'guacamole-common-js';

/** X11 keysyms for the keys we send on the user's behalf. */
export const KEYSYM = {
	ControlLeft: 0xffe3,
	AltLeft: 0xffe9,
	Delete: 0xffff
} as const;
