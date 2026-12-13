# Benchmark results

Corpus **70** observations · queries **75** (lexical 25 / paraphrase 25 / conceptual 25) · top_k **10**

Both arms rank the **same candidate pool** with the same keyword scores; only the ranking differs.

**Engram first stage:** reachability@40 0.720 (share of queries with at least one target in its top 40) · recall@40 0.667 (mean share of targets covered). A reranker cannot beat reachability.

## Summary Metrics

| Metric | keyword | semantic | engram | engram+vectors | engram+pipeline |
| :--- | ---: | ---: | ---: | ---: | ---: |
| recall@1 | 0.420 | 0.660 | 0.433 | 0.453 | 0.500 |
| recall@5 | 0.560 | 0.840 | 0.587 | 0.607 | 0.633 |
| recall@10 | 0.620 | 0.920 | 0.640 | 0.653 | 0.660 |
| mrr@10 | 0.575 | 0.852 | 0.603 | 0.626 | 0.669 |
| ndcg@5 | 0.530 | 0.798 | 0.555 | 0.578 | 0.614 |
| ndcg@10 | 0.554 | 0.828 | 0.574 | 0.596 | 0.624 |
| p50/p95 latency | 0.1 ms / 0.1 ms | 1050.0 ms / 11326.5 ms | 0.7 ms / 0.9 ms | 1006.4 ms / 10993.4 ms | 1122.7 ms / 8339.7 ms |

## By Query Class

| Class | Arm | recall@1 | recall@5 | mrr@10 | ndcg@5 |
| :--- | :--- | ---: | ---: | ---: | ---: |
| lexical | keyword | 0.980 | 0.980 | 1.000 | 0.985 |
| lexical | semantic | 0.980 | 1.000 | 1.000 | 0.995 |
| lexical | engram | 0.980 | 0.980 | 1.000 | 0.985 |
| lexical | engram+vectors | 0.960 | 0.980 | 0.980 | 0.975 |
| lexical | engram+pipeline | 0.980 | 0.980 | 1.000 | 0.985 |
| paraphrase | keyword | 0.000 | 0.040 | 0.021 | 0.015 |
| paraphrase | semantic | 0.620 | 0.840 | 0.722 | 0.737 |
| paraphrase | engram | 0.040 | 0.120 | 0.083 | 0.085 |
| paraphrase | engram+vectors | 0.080 | 0.200 | 0.133 | 0.150 |
| paraphrase | engram+pipeline | 0.120 | 0.200 | 0.148 | 0.161 |
| conceptual | keyword | 0.280 | 0.660 | 0.703 | 0.590 |
| conceptual | semantic | 0.380 | 0.680 | 0.834 | 0.663 |
| conceptual | engram | 0.280 | 0.660 | 0.727 | 0.596 |
| conceptual | engram+vectors | 0.320 | 0.640 | 0.765 | 0.607 |
| conceptual | engram+pipeline | 0.400 | 0.720 | 0.860 | 0.695 |

## Pooling Report

The following IDs were retrieved by at least one arm but were not in the ground truth for their query:

**Total unjudged IDs: 1528**

| Query | Unjudged IDs |
| :--- | :--- |
| How to configure the NAN_API_KEY? | 2, 3, 4, 5, 6, 7, 8, 9, 10, 69, 16, 17, 18, 25, 31, 32, 34, 36, 43, 44, 48, 50, 60, 61 |
| Integración de Engram con Pi | 1, 2, 3, 5, 7, 8, 9, 10, 12, 16, 20, 33, 51, 52, 55, 56, 57, 58 |
| using pyproject.toml for packaging | 1, 2, 3, 4, 5, 6, 66, 68, 9, 12, 21, 23, 27, 28, 29, 30, 32, 47, 48, 51, 57, 59, 60 |
| git worktree management | 1, 34, 2, 3, 4, 70, 16, 19, 23, 24, 25, 27, 29 |
| threshold de reranking | 1, 2, 4, 5, 38, 6, 7, 8, 9, 40, 36, 37, 39, 56 |
| subagent delegation protocol | 1, 2, 3, 4, 5, 6, 7, 8, 9, 65, 12, 17, 18, 20, 61 |
| security of API tokens | 1, 34, 35, 2, 3, 4, 5, 6, 33, 9, 65, 61 |
| receta de carbonara auténtica | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 37, 40, 43, 47, 52, 56 |
| Procedures for setting up the smart service's access info? | 2, 3, 4, 5, 6, 7, 8, 9, 10, 65, 12, 23, 31, 32, 34, 35, 44, 48, 49, 59, 60, 61, 63 |
| Cómo conectar la memoria con la interfaz de usuario | 1, 2, 3, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70 |
| managing requirements in recent scripting languages | 1, 2, 67, 68, 69, 3, 4, 5, 9, 10, 11, 15, 16, 19, 21, 56, 58 |
| methods for protecting secret access keys | 1, 2, 3, 4, 5, 6, 7, 8, 9, 66, 12, 23, 32, 33, 34, 35, 36, 39, 48, 49, 54, 57, 59, 60, 61 |
| instrucciones para cocinar pasta italiana clásica | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 36, 40, 45, 47, 56 |
| metodología de desarrollo basada en tareas limitadas | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 15, 16, 19, 23, 36, 55, 57, 61 |
| maintaining several active states of work in parallel | 1, 2, 3, 4, 5, 70, 6, 7, 9, 11, 16, 17, 19, 20, 55, 57, 58 |
| permanencia de datos entre ejecuciones | 1, 2, 3, 4, 5, 7, 9, 10, 20, 33, 35, 42, 55, 56, 57 |
| relation between reranking scores and semantic search quality | 1, 2, 4, 36, 38, 5, 39, 40, 67, 52, 56 |
| cómo influye el proveedor de embeddings en la interfaz de Pi | 1, 3, 4, 5, 6, 8, 9, 10, 36, 56, 61 |
| securing agent communications in the ODD framework | 1, 2, 3, 6, 11, 13, 16, 17, 18, 20, 25, 31, 33, 34, 44 |
| Python project structure for memory modules | 1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70 |
| managing code changes during bounded tasks | 32, 68, 70, 9, 14, 15, 19, 52, 53, 22, 23, 58, 28 |
| comparación entre el fallback de palabras clave y el rerank semántico | 1, 2, 3, 4, 5, 6, 7, 8, 9, 37, 39, 40, 42, 56 |
| how to protect long-term memory observations | 33, 1, 2, 6, 7, 9, 10, 20, 55, 56, 57 |
| delegación de tareas y gestión de credenciales | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 17, 19, 32, 33, 34, 61 |
| Docker containerization for consistency | 64, 1, 2, 3, 4, 5, 6, 7, 8, 9, 66, 68, 12, 20, 21, 26, 27, 32, 39, 48, 49, 52, 59, 60, 63 |
| Unit testing best practices | 1, 2, 3, 4, 5, 6, 7, 8, 9, 70, 11, 66, 23, 27, 32, 52, 61 |
| CI/CD pipelines delivery | 1, 2, 3, 4, 5, 6, 7, 8, 9, 68, 65, 10, 11, 32, 51, 61, 63 |
| asyncio and concurrency | 64, 1, 2, 3, 4, 5, 6, 7, 8, 9, 65, 67, 16, 17, 19, 26, 27, 28, 35, 39, 40, 45, 49, 54, 57, 60, 61, 63 |
| Kubernetes orchestration | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 65, 32, 51, 52, 61, 63 |
| TypeScript for web apps | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 65, 12, 20, 21, 23, 24, 68, 26, 28, 29, 39, 48, 49, 50, 51, 52, 54, 59, 60, 61 |
| SQL vs NoSQL comparison | 64, 1, 2, 3, 4, 5, 6, 7, 8, 69, 24, 36, 39, 40, 56, 63 |
| Microservices architecture | 1, 2, 3, 4, 5, 6, 7, 8, 9, 68, 65, 11, 10, 51, 52, 61 |
| API rate limiting | 1, 2, 3, 4, 5, 6, 7, 65, 9, 10, 70, 17, 23, 31, 32, 33, 34, 38, 62 |
| Cache invalidation strategies | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 34, 55, 56, 57, 61 |
| JSONL format usage | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 56, 61, 31 |
| Linux command line | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 68, 14, 24, 31, 32, 35, 36, 52, 56, 59 |
| Machine learning models | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 37, 55, 56 |
| Webhooks integration | 2, 3, 1, 4, 6, 5, 7, 8, 9, 10, 34, 12, 19, 61 |
| Data normalization | 33, 1, 67, 35, 2, 3, 4, 5, 6, 38, 55, 56, 57, 59 |
| Memory compaction | 1, 2, 3, 4, 6, 7, 8, 9, 10, 20, 56, 57, 62 |
| Environment variable secrets | 1, 2, 3, 4, 5, 6, 7, 34, 33, 10, 51, 27, 61, 31 |
| How to avoid direct entry of private info in software? | 1, 2, 3, 4, 5, 6, 7, 8, 10, 15, 27, 31, 33, 34, 35, 46, 61 |
| Utilizing separate software bundles for reliable application runs | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 66, 21, 23, 68, 27, 39, 48, 49, 52, 54, 55, 59, 60 |
| Implementing tiny checks to confirm programmatic logic | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 15, 19, 25, 32, 52, 61 |
| Streamlining deployment through repetitive release processes | 1, 2, 3, 4, 5, 6, 7, 8, 9, 68, 11, 19, 29, 51, 55, 57, 63 |
| Executing many operations simultaneously without pausing | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 21, 22, 54, 55, 56, 61 |
| Controlling large groups of isolated software packages | 1, 2, 66, 3, 4, 5, 6, 7, 8, 9, 16, 27, 51, 52, 55, 59, 63 |
| Providing structural assurance for browser-based coding | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 15, 19, 23, 36, 39, 48, 49, 51, 52, 54, 59, 60, 61 |
| Deciding on database varieties for information persistence | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 66, 12, 68, 69, 20, 23, 37, 39, 48, 49, 54, 55, 56, 57, 59, 60 |
| Constructing networks composed of numerous tiny units | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 37, 16, 55, 56, 57 |
| Regulating how often remote requests arrive | 1, 2, 3, 4, 5, 6, 7, 8, 9, 65, 12, 33, 34, 40, 55, 58, 62 |
| Refreshing or purging old entries in a short-term repository | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 63, 64, 65, 66, 67, 68, 69, 70 |
| One way to organize records as sequential lines | 64, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 19, 27, 35, 52, 55, 56, 57 |
| Operating via terminal-based input sequences | 1, 2, 3, 36, 4, 5, 7, 6, 8, 9, 10, 65, 12, 56 |
| Picking math-based logic for automated thinking | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 66, 12, 16, 20, 36, 39, 48, 49, 52, 54, 55, 56, 59, 60 |
| Instantaneous alerts sent through web protocols | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 66, 25, 34, 50, 54, 55, 61 |
| Structuring details to minimize duplicate entries | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 19, 33, 34, 55, 56, 57 |
| Reducing volume of kept records for efficiency | 64, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 66, 12, 20, 23, 33, 39, 40, 48, 49, 54, 56, 57, 59, 60, 61 |
| Relationship between reranking calibration and retrieval quality | 2, 4, 37, 5, 8, 40, 39, 67, 20, 52, 55, 56, 57 |
| How embeddings impact the user interface | 1, 3, 4, 5, 6, 8, 9, 10, 69, 25, 33, 34, 36, 37, 38, 40, 44, 50, 56 |
| Securing communication in the ODD framework | 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 69, 16, 17, 25, 31, 33, 35, 37, 44, 50, 56, 61 |
| Python module structure for memory management | 1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70 |
| Managing code changes during bounded tasks | 32, 68, 70, 9, 14, 15, 19, 52, 53, 22, 23, 58, 28 |
| Comparison of keyword fallback and semantic reranking | 1, 2, 3, 4, 5, 37, 39, 40, 56 |
| How to protect long-term memory observations | 33, 1, 2, 6, 7, 9, 10, 20, 55, 56, 57 |
| Task delegation and credential management | 1, 69, 6, 9, 11, 13, 14, 17, 19, 21, 22, 29, 32, 33, 34, 35, 57 |
| Impact of semantic search on discovery vs keyword search | 1, 2, 34, 36, 39, 5, 40, 3, 56, 24 |
| Managing dependencies in large Python projects | 1, 66, 58, 68, 59, 9, 21, 27, 28, 30 |
| Security of agent-to-parent interaction | 1, 2, 35, 3, 33, 6, 9, 16, 18, 20, 31 |
| The role of reranking in precision and recall | 1, 2, 4, 5, 6, 7, 8, 67, 10, 69, 17, 19, 35, 36, 37, 38, 39, 49, 56, 57, 60 |
| Benefits of using topic keys for organization | 1, 2, 3, 4, 5, 6, 66, 9, 12, 23, 31, 36, 37, 39, 47, 48, 49, 51, 55, 56, 59, 60 |
| Handling concurrency in Python with asyncio | 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70 |
| Impact of environment variables on API security | 1, 34, 35, 2, 3, 33, 6, 51, 27, 61 |
| How semantic similarity improves discovery | 1, 2, 3, 4, 5, 36, 38, 39, 40, 28 |
| Relationship between data normalization and consistency | 1, 2, 3, 4, 5, 67, 17, 20, 33, 35, 38, 39, 40, 45, 55, 56, 57, 59, 60 |

_2026-11-29T18:27:59+0100 · `run_benchmark.py --arms keyword,semantic,engram,engram+vectors,engram+pipeline`_
