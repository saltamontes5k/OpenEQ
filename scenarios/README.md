# Probe scenarios

Each file is a `questprobe --scenario` step list. Two steps are worth
calling out for parcel testing:

- `parcel_claim`: claims parcels from the NPC named by the step's `npc`
  anchor. Every `{slot, item_id}` pair must match a `character_parcels` row
  (slot id and item id); the server moves the item into inventory and
  deletes the row. A mismatch is ignored silently, and a claim the
  inventory cannot take answers with the parcel-merchant message, so read
  the `parcel|` lines rather than assuming success. There is no parcel
  window in this client: the step sends the raw RoF2 retrieve packet.
- `move_item` with `to_kind: 1`: banks an item (needs a banker within
  range). Useful to open a general inventory slot for a claim, because a
  claim needs somewhere to land before it delivers anything.

A claim also needs a live NPC entity id in the same zone; the server does
not check that it is a parcel merchant.