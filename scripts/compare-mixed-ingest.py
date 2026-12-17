"""Compare two release builds of mixed-ingest-bench on the same machine."""

import argparse
import statistics
import subprocess


def measure(binary, profile, seconds, flags, cuts):
    command = [binary, profile, str(seconds), *flags]
    if cuts:
        command.append("--cuts")
    output = subprocess.check_output(command, text=True, timeout=60).splitlines()
    name, duration, parts, size, digest, elapsed = output[0].split()
    if (name, int(duration)) != (profile, seconds) or min(int(parts), int(size)) <= 0:
        raise ValueError(f"Unexpected workload from {binary}")
    proof = (parts, size, digest)
    if not cuts:
        return proof, {"part": int(elapsed) / int(parts) / 1000}
    label, *times = output[1].split()
    values = dict(field.split("=") for field in times)
    if label != "cut_ns" or set(values) != {"p50", "p95", "p99"}:
        raise ValueError(f"Unexpected cut metrics from {binary}")
    return proof, {name: int(ns) / 1000 for name, ns in values.items()}


def compare(binaries, profile, seconds, pairs):
    # The sealed window must also agree between owned and borrowed dispatch.
    expected = None
    modes = (("budgeted", ("--owned", "--budget")), ("owned", ("--owned",)), ("borrowed", ()))
    for mode, flags in modes:
        for cuts in (False, True):
            results = [[], []]
            for pair in range(pairs):
                for index in ((0, 1) if pair % 2 == 0 else (1, 0)):
                    proof, scores = measure(binaries[index], profile, seconds, flags, cuts)
                    if expected is None:
                        expected = proof
                    if proof != expected:
                        raise ValueError(f"{profile} output differs: {proof} vs {expected}")
                    results[index].append(scores)
            for metric in results[0][0]:
                before, after = [[row[metric] for row in rows] for rows in results]
                old, new = statistics.median(before), statistics.median(after)
                wins = sum(b < a for a, b in zip(before, after))
                print(f"{profile} {mode} {metric} {old:.3f} -> {new:.3f} µs "
                      f"({100 * (new / old - 1):+.1f}%, {wins}/{pairs} faster)")
    print(profile, "verified parts, bytes and SHA-256", *expected)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline")
    parser.add_argument("candidate")
    parser.add_argument("--seconds", type=int, default=2400)
    parser.add_argument("--pairs", type=int, default=16)
    args = parser.parse_args()
    if not 1 <= args.seconds <= 86400 or not 2 <= args.pairs <= 100 or args.pairs % 2:
        parser.error("use 1 to 86400 seconds and an even number of pairs from 2 to 100")
    for profile in ("variable", "fixed"):
        compare([args.baseline, args.candidate], profile, args.seconds, args.pairs)
