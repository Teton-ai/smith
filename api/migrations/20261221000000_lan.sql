-- A LAN is a gateway MAC + subnet. Rows are kept when their devices leave, so later
-- state about the LAN (e.g. reachability) survives devices coming and going.
CREATE TABLE lan (
    id          SERIAL      PRIMARY KEY,
    gateway_mac MACADDR     NOT NULL,
    network     CIDR        NOT NULL,
    -- Latest reported; the same MAC + subnet practically always has the same gateway IP.
    gateway_ip  INET        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (gateway_mac, network)
);

-- The LAN of each device's default route, so a device is on at most one LAN.
CREATE TABLE lan_member (
    device_id INTEGER     PRIMARY KEY REFERENCES device (id) ON DELETE CASCADE,
    lan_id    INTEGER     NOT NULL REFERENCES lan (id),
    interface TEXT        NOT NULL,
    address   INET        NOT NULL,
    -- Only reset when the device moves to another LAN.
    joined_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX lan_member_lan_idx ON lan_member (lan_id);

-- Devices only resend system_info when it changes, so seed membership from the addresses
-- already recorded. Devices with several gateways wait for a report with route metrics.
CREATE TEMP TABLE lan_backfill ON COMMIT DROP AS
SELECT DISTINCT ON (device_id) device_id, interface, address, gateway_ip, gateway_mac
FROM device_interface_address
WHERE gateway_mac IS NOT NULL
  AND device_id IN (
      -- Routes, not addresses: several addresses can sit behind the same gateway.
      SELECT device_id
      FROM device_interface_address
      WHERE gateway_ip IS NOT NULL
      GROUP BY device_id
      HAVING COUNT(DISTINCT (interface, gateway_ip, network(address))) = 1
  )
ORDER BY device_id, address;

INSERT INTO lan (gateway_mac, network, gateway_ip)
SELECT DISTINCT ON (gateway_mac, network(address)) gateway_mac, network(address), gateway_ip
FROM lan_backfill
ORDER BY gateway_mac, network(address), gateway_ip;

INSERT INTO lan_member (device_id, lan_id, interface, address)
SELECT b.device_id, lan.id, b.interface, b.address
FROM lan_backfill b
JOIN lan ON lan.gateway_mac = b.gateway_mac AND lan.network = network(b.address);
