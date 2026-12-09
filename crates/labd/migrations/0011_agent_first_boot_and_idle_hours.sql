-- Custom image agent first-boot flag and idle auto-stop attribution.
--
-- images.agent_first_boot: for a base image made from a machine with the ControlUp agent,
--   1 = installed with Start on first boot and the machine wasn't restarted since (each
--   clone registers as its own device), 0 = the agent had already started on the source
--   machine, NULL = not known (images made before this column).
-- machines.idle_stopped_hours: set when labd stopped the machine for being idle that many
--   hours; cleared when its state changes again (started, archived, ...).
ALTER TABLE images ADD COLUMN agent_first_boot INTEGER;
ALTER TABLE machines ADD COLUMN idle_stopped_hours INTEGER;
