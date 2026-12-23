# Loss accounting test on two nodes

Tests a new csid binary on real radios, beside the deployed one. It answers three
questions:

1. Does the new binary capture as well as the deployed one?
2. After a forced overflow, does the session continue and count the loss?
3. How many numbered frames become a CSI record?

It changes no driver, unit, network setting or installed file, and it needs no
reboot. Management runs on `wlan0`, which is a different radio. All output goes to
`/var/tmp/csid-loss`.

## Result of 2026-12-22

monad08 and monad09, channel 48, 20 MHz, csid 0.10.0 with the loss counters against
the deployed 0.9.1. monad01 sent its usual 250 frames/s all the time.

| Test | Result |
|---|---|
| Old and new in turn, 4 runs of 90 s | 247.9 to 248.2 records/s in all four, no loss counted by the new one |
| New one stopped for 90 s in a 150 s session | session `complete`, 1 overflow, 15,228 records counted as lost |
| 18,761 numbered frames at 250/s | 18,614 became a record, 99.22 % |
| 75,084 numbered frames at 1,000/s | 74,339 became a record, 99.01 % |

- The overflow count is right: 22,323 records + 15,228 lost = 37,551, which is
  250.3/s over 150 s, the rate of the transmitter.
- In both numbered runs the host counted no loss, and the driver printed no
  warning. The missing frames were thus lost before the CSI socket: on the air, in
  the firmware, or silently in the driver. The test cannot tell these apart.
- The longest gap was 4 frames. This is one run per rate, on one link, so it has no
  interval.
- In the stall, the time-transfer socket lost frames too, and the tested build did
  not count that loss. csid 0.11.0 counts it in `summary.timesync.socket_lost`. That
  counter was tested on loopback only, so read it when this test runs again.

The raw files are in `.cache/csid-loss-test/radio-2026-12-22/` of the
monad-knowledge checkout.

## Before the test

> **Warning.** Only one process per node can receive CSI. A fleet capture on the
> same node stops receiving records. Its unit must be stopped first.

> **Warning.** The numbered frames reach every receiver on the channel. Each number
> is a new source address there. Record the time window, and leave it out of any
> analysis of the other captures.

1. Take a fleet lease (`monad-knowledge schedule lease`), or choose nodes that no
   running entry uses. Without a lease, the scheduler starts the unit again.
2. Make sure that a transmitter runs on the channel.
3. Stop the `csid@` unit on both nodes, if one runs.

## Run it

On the workstation, for each node:

```bash
ssh <node> mkdir -p /var/tmp/csid-loss/bin /var/tmp/csid-loss/spool
scp .cache/csid-loss-test/csid <node>:/var/tmp/csid-loss/bin/csid
scp repos/csid/tests/node-loss/*.toml repos/csid/tests/node-loss/ab-and-stall.sh <node>:/var/tmp/csid-loss/
```

On the nodes, each in `tmux`:

```bash
# First node, 6 minutes: old and new in turn.
sudo bash /var/tmp/csid-loss/ab-and-stall.sh ab

# Second node, 3 minutes, at the same time: forced overflow.
sudo bash /var/tmp/csid-loss/ab-and-stall.sh stall

# Then the numbered frames, 4 minutes. Give both nodes the same start time,
# about a minute ahead, in epoch seconds.
sudo bash /var/tmp/csid-loss/ab-and-stall.sh rx <epoch>
sudo bash /var/tmp/csid-loss/ab-and-stall.sh tx <epoch>
```

Each command ends with `ALL-DONE`.

## Read the result

```bash
sudo sh -c "jq '{version: .environment.csid_version, status, summary}' /var/tmp/csid-loss/spool/*/metadata.json"

# --sent is summary.inject.sent of the transmitter's session.
/var/tmp/csid-loss/bin/csid retention <segment>/capture.csiq.zst --prefix 02:4d:4e --sent <count>
```

If the stall run shows `socket_lost` = 0, the 90 s stop did not fill the buffer.
Repeat it with a longer stop.

## Finish

1. Check that no test process runs: `pgrep -a -x csid | awk '$3 == "run"'`.
2. Copy `/var/tmp/csid-loss` to the workstation, then delete it on the nodes.
3. Release the lease. The scheduler starts the stopped units again within about ten
   minutes.
4. Check that `csid@` is `active` on both nodes.

## If something goes wrong

| Problem | Action |
|---|---|
| The connection drops | Reconnect, then `tmux attach`. Each run ends by itself. |
| The process stays stopped | `sudo pkill -CONT -f '^/var/tmp/csid-loss/bin/csid run'` |
| No records arrive | End the test. Do not reload the driver. |

> **Warning.** Never run `modprobe -r iwlmvm iwlwifi` on the node. It blocks the
> network stack, and only a power cycle recovers the node.
