using Xunit;

// The tests start real processes and read the allocation counter of a running app within 10% of a target: a busy machine
// delays that read, so the test classes run one after another.
[assembly: CollectionBehavior(DisableTestParallelization = true)]
