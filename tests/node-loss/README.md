# Loss accounting test on one node

Runs the deployed csid and a new csid one after the other on an idle node, while
another node transmits. Then it stops the new csid for 90 s to force an overflow.
It answers two questions:

1. Does the new binary capture as well as the deployed one?
2. After a forced overflow, does the session continue and count the loss?

Status: **not run yet.** The configs were checked with `csid validate` for the new
binary only. Step 3 checks the deployed one.

## What the test does not touch

It changes no driver, unit, network setting or installed file. It needs no
reboot. Management runs on `wlan0`, which belongs to a different radio. All
output goes to `/var/tmp/csid-loss`.

## Conditions

> **Warning.** Only one process per node can receive CSI. If you start this test
> beside a fleet capture, that capture stops receiving records.

- The node is not in the running entry of the fleet plan. For monad08 this is entry
  `2026-12-29-08` (21:30 to 23:55), after the plan change is merged.
- The entry is armed and monad01 transmits. The entry has exactly the minimum of 6
  receivers, so one more dead node cancels it. Without the transmitter the test
  proves nothing. On monad01, `pgrep -a -x csid` must show a line with
  `run explore-lib-ref-block-tx`.
- Start at 21:45 or later. Finish by 23:15. The next entry starts at 00:05.

## Steps

On the workstation, from the root of the monad-knowledge repository:

```bash
ssh monad08 mkdir -p /var/tmp/csid-loss/bin /var/tmp/csid-loss/spool
scp .cache/csid-loss-test/csid monad08:/var/tmp/csid-loss/bin/csid
scp repos/csid/tests/node-loss/*.toml monad08:/var/tmp/csid-loss/
ssh monad08
```

On monad08:

```bash
# 1. The binary arrived whole. Expect 7793468f...8561a0.
sha256sum /var/tmp/csid-loss/bin/csid

# 2. No capture runs. Expect no output. If a line appears, stop here.
pgrep -a -x csid | awk '$3 == "run"'

# 3. Both configs are valid. Expect "configuration is valid." twice.
/usr/local/bin/csid validate loss-test --config /var/tmp/csid-loss/config-old.toml --experiments /var/tmp/csid-loss
/var/tmp/csid-loss/bin/csid validate loss-test --config /var/tmp/csid-loss/config-new.toml --experiments /var/tmp/csid-loss

# 4. A terminal that survives a lost connection.
tmux new -s csid-loss

# 5. Deployed binary, 10 minutes.
sudo /usr/local/bin/csid run loss-test --config /var/tmp/csid-loss/config-old.toml --experiments /var/tmp/csid-loss --duration 10m

# 6. New binary, 10 minutes.
sudo /var/tmp/csid-loss/bin/csid run loss-test --config /var/tmp/csid-loss/config-new.toml --experiments /var/tmp/csid-loss --duration 10m

# 7. New binary, 5 minutes, with the forced overflow. Start this one,
#    then run step 8 in a second tmux window (Ctrl-b c) after about one minute.
sudo /var/tmp/csid-loss/bin/csid run loss-test --config /var/tmp/csid-loss/config-new.toml --experiments /var/tmp/csid-loss --duration 5m

# 8. Stop the test process for 90 s, then continue it.
sudo sh -c "pkill -STOP -f '^/var/tmp/csid-loss/bin/csid run'; sleep 90; pkill -CONT -f '^/var/tmp/csid-loss/bin/csid run'"
```

During step 8, the first window can show `Stopped` and return to the prompt,
because `sudo` stops together with its child. This is expected. After step 8
finishes, type `fg` in the first window and wait for the session to end.

Keep the word `run` directly after the binary. `radio-hearing.sh` looks for it
there before it repairs the radio, and so does step 2.

## Read the result

```bash
sudo sh -c "jq '{version: .environment.csid_version, status, summary}' /var/tmp/csid-loss/spool/*/metadata.json"
```

| Session | Expected |
|---|---|
| Step 5 | closes normally, has no `loss` block |
| Step 6 | mean rate close to step 5, `socket_lost` = 0, `queue_dropped` = 0, `socket_buffer_bytes` = 16777216 |
| Step 7 | closes normally, `socket_overflows` of 1 or more, `socket_lost` above 0 |

If step 7 shows `socket_lost` = 0, the 90 s stop did not fill the buffer. That is
not a failure. Repeat steps 7 and 8 with a longer stop.

The rates of steps 5 and 6 come from different minutes. A small difference
between them is not evidence for either binary.

The test does not cover `inject.seq_in_mac`. That needs a second node that
transmits with the new binary.

## Finish

```bash
# Expect no output. If a line appears: sudo pkill -INT -f 'csid run loss-test'
pgrep -a -x csid | awk '$3 == "run"'
sudo tar -C /var/tmp/csid-loss -cf /var/tmp/csid-loss-result.tar spool
```

Copy the archive to the workstation, then delete it and `/var/tmp/csid-loss` on
the node:

```bash
scp monad08:/var/tmp/csid-loss-result.tar .cache/csid-loss-test/
ssh -t monad08 sudo rm -r /var/tmp/csid-loss /var/tmp/csid-loss-result.tar
```

## If something goes wrong

| Problem | Action |
|---|---|
| The connection drops | Reconnect, then `tmux attach -t csid-loss`. Each run ends by itself. |
| The process stays stopped | `sudo pkill -CONT -f '^/var/tmp/csid-loss/bin/csid run'` |
| No records arrive | End the test. Do not reload the driver. |

> **Warning.** Never run `modprobe -r iwlmvm iwlwifi` on the node. It blocks the
> network stack, and only a power cycle recovers the node.
