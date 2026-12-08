// Sharing (PM decision, prototype rev 1): `shared` = shared with the whole team.
// The PM's copy is SHARE_HELP_FULL, but labd's can_act still covers only the owner and
// admins, so teammates can only *see* a shared machine today. Switch to the full copy once
// labd lets teammates act on shared machines (reported as an API gap).
export const SHARE_HELP_FULL = 'Teammates can open and use this machine.';
export const SHARE_HELP = 'Teammates can see it and its activity. For now, only you and admins can open or change it.';
