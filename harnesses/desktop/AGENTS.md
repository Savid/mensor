# desktop-harness

Read the [harness contract](../kit/HARNESS.md). Keep desktop operations
independent of the caller and the application being automated.

- Test only on disposable guests. Leave host displays, clipboard, input
  devices and personal accounts alone. Use synthetic data for fixtures.
- Keep policy, session ownership and the screen lease in the daemon.
  Helper requests contain bounded data. Never execute caller-supplied code.
- Revalidate the observation just before input. Drop targets on release
  and lease expiry. An incomplete accessibility tree may omit a modal.
- Report a refusal only if no input was sent. After a partial or uncertain
  action, report what is known and stop. Always release held keys.
- Bound probes and inserts below the transport timeout. Use monotonic time.
  Keep observation and action separate. Never retry a delivered action.

Run `make check` and `make test-desktop` from the workspace root. The
first includes display-free Python tests. The second runs isolated
Mutter and X11 integration tests in Docker. Record which native backends
were exercised when changing compositor-specific behavior.

For macOS changes run `make test-macos` on a Mac. Keep those tests free of
WindowServer, input events and permission prompts. `tests/live.rs` has them
all, and `make test-macos-screen` runs it: only on CI's Mac or another
disposable one, as it takes the screen and changes privacy settings. For Swift pixel comparisons validate pixel
format, stride and buffer length before reading rows. Keep pointers inside
the lifetime of the backing data or the locked pixel buffer.
