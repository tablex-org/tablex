# Vendored gpui-pre-macros 0.3.14

A copy of `gpui-pre-macros` 0.3.14 from crates.io (Apache-2.0, licence in this directory) minus its
tests, with one change. The workspace uses it through `[patch.crates-io]` in the root `Cargo.toml`.

1. **Test teardown quits the test context.** The `#[gpui::test]` teardown (`src/test.rs`, the three
   places that build a `TestAppContext`) called `App::quit`, which does nothing on the test
   platform. The test context's own `quit` (run the `on_quit` hooks, then `App::shutdown`) never
   ran, so the boxed `VisualTestContext` of every window stayed alive, and with it the whole `App`,
   its entities, the driver handles and their thread pools, for the rest of the test process. The
   copy calls `TestAppContext::quit`, as gpui's own property tests already do. Parking is allowed
   around that call: the app's quit handlers (closing sessions and tunnels on a thread, with a timer)
   run for real, and the test scheduler refuses a wake-up from a thread it did not start unless the
   test allows parking.

Drop the copy once an upstream release does this.
