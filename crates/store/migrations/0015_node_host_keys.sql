-- Host keys belong to whoever connects: the hub itself ('') or a node.
-- Sites often use the same private addresses for different machines.
ALTER TABLE ssh_host_keys ADD COLUMN node text NOT NULL DEFAULT '';
ALTER TABLE ssh_host_keys DROP CONSTRAINT ssh_host_keys_pkey;
ALTER TABLE ssh_host_keys ADD PRIMARY KEY (node, address, port);
