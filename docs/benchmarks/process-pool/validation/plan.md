# Process pool follow-up decision rules

Compare b24a1cd (main), edfb9e3df2 (off) and edfb9e3df2 with POOL_PROBE=all
(on). No changes to the default Resolver cap. Before inspecting results,
set these upper bounds on regression for a one-sided 95% paired block
bootstrap interval. Use differences of medians for absolute thresholds,
ratios of medians or p95s for relative thresholds.

* No-op median +1 ms, one-file median +3% or +2 ms, one-file p95 +5%.
* Cold and warm JSON medians must improve at least 10% and 5%.
* Medium and large median +3%, CPU-heavy and watch median +5%.
* Require byte agreement and lower small-build CPU and memory.

Run 240 incremental blocks with duplicate labels for each binary setting
to estimate A/A variability. Compare the first labels for inference.
Run 60 clean blocks, then screen load skew and confirm concerning results
with 30 blocks or more. Include all observations, even throttled samples.
An inconclusive bound cannot authorize a default change. Require independent
multicore evidence before generalizing a result on a two-CPU quota.

## Independent precision runs

After the 500-block incremental and 30-block skew experiments, repeat the
uncertain tails once in 2,000 fresh blocks and the alternating and
resolver-first patterns in 100 fresh blocks. Use separate seed 53024.
Keep both sets. Do not pool trials or discard a failed screen. Measure
64, 500 and 1,000 inputs with the new binary. Include the medium/large
comparisons even though the default settings bypass adaptive sampling
above 16 ready actions.
