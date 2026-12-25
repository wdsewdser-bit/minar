// --test-timeout fails a hung test but its process stays open, so `npm test` would never return.
// --test-force-exit is no substitute: it silently drops tests registered after a top-level await.
if (process.env.NODE_TEST_CONTEXT)
  setTimeout(() => {
    console.error("This test file did not end within 10 minutes; stopping it.");
    process.exit(1);
  }, 600_000).unref();
