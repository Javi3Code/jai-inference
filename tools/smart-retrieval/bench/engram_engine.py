"""
Replica of Engram's retrieval engine using SQLite FTS5.
Used for benchmarking the LEGO composition.
"""

import sqlite3
import json
import re
from pathlib import Path
from typing import Any, Dict, List

class EngramEngine:
    """
    A standalone, in-memory (or temp file) replica of the Engram retrieval engine.
    It uses SQLite FTS5 with a trigram tokenizer to replicate Engram's lexical search.
    
    WARNING: This is a REPLICA of Engram's engine, not a direct call into a live Engram 
    instance. It uses a local SQLite database to simulate the behavior of the 
    actual Engram memory store.
    """

    def __init__(self, corpus_path: Path, db_path: Path = None):
        self.corpus_path = corpus_path
        if db_path is None:
            import tempfile
            self.db_path = Path(tempfile.gettempdir()) / f"engram_replica_{hash(corpus_path)}.db"
        else:
            self.db_path = db_path
            
        self._initialize_db()

    def _initialize_db(self):
        """Sets up the schema and loads the corpus."""
        conn = sqlite3.connect(str(self.db_path))
        cursor = conn.cursor()

        # Clean up if it already exists
        cursor.execute("DROP TABLE IF EXISTS observations")
        cursor.execute("DROP TABLE IF EXISTS observations_fts")

        # Create the observations table
        # We include the columns as defined in the spec, even if not in our corpus.
        cursor.execute("""
            CREATE TABLE observations (
                id INTEGER PRIMARY KEY,
                title TEXT,
                content TEXT,
                tool_name TEXT,
                type TEXT,
                project TEXT,
                topic_key TEXT,
                embedding BLOB
            )
        """)

        # Create the FTS5 table using external content
        # Using the exact tokenizer from the spec: trigram remove_diacritics 1
        # Note: 'remove_diacritics' is a specific tokenizer option in some SQLite distributions.
        # If it fails, we'll fall back to a standard trigram tokenizer.
        try:
            cursor.execute("""
                CREATE VIRTUAL TABLE observations_fts USING fts5(
                    title, content, tool_name, type, project, topic_key,
                    content='observations',
                    tokenize='trigram remove_diacritics 1'
                )
            """)
        except sqlite3.OperationalError:
            # Fallback if 'remove_diacritics' is not supported by the installed SQLite
            cursor.execute("""
                CREATE VIRTUAL TABLE observations_fts USING fts5(
                    title, content, tool_name, type, project, topic_key,
                    content='observations',
                    tokenize='trigram'
                )
            """)

        # Load data
        with self.corpus_path.open('r', encoding='utf-8') as f:
            for line in f:
                item = json.loads(line)
                cursor.execute("""
                    INSERT INTO observations (id, title, content, tool_name, type, project, topic_key)
                    VALUES (?, ?, ?, ?, ?, ?, ?)
                """, (
                    item['id'],
                    item.get('title', ''),
                    item.get('content', ''),
                    item.get('tool_name', ''),
                    item.get('type', ''),
                    item.get('project', ''),
                    item.get('topic_key', '')
                ))

        # Populate the FTS index
        cursor.execute("INSERT INTO observations_fts(observations_fts) VALUES('rebuild')")
        
        conn.commit()
        conn.close()

    def _build_or_query(self, query: str) -> str:
        """
        Implements the query builder described in the facts:
        Terms of >=3 chars, double-quoted and joined by ' OR '.
        """
        tokens = re.findall(r"[a-z0-9_]+", query.lower())
        # Filter for tokens >= 3 chars
        long_tokens = [f'"{t}"' for t in tokens if len(t) >= 3]
        
        if not long_tokens:
            return query # Fallback to raw query if no long tokens found
        
        return " OR ".join(long_tokens)

    def search(self, query: str, k: int = 10) -> List[Dict[str, Any]]:
        """
        Executes a search using FTS5 MATCH and BM25 ranking.
        """
        conn = sqlite3.connect(str(self.db_path))
        conn.row_factory = sqlite3.Row
        cursor = conn.cursor()

        fts_query = self._build_or_query(query)
        
        # Engram uses the 'observations_fts' external content table with bm25()
        # The query uses MATCH against the fts table.
        try:
            cursor.execute(f"""
                SELECT 
                    o.id, o.title, o.content, 
                    bm25(observations_fts) as score
                FROM observations o
                JOIN observations_fts f ON o.id = f.rowid
                WHERE observations_fts MATCH ?
                ORDER BY score
                LIMIT ?
            """, (fts_query, k))
            
            results = []
            for row in cursor.fetchall():
                results.append({
                    "id": row["id"],
                    "title": row["title"],
                    "content": row["content"],
                    # SQLite's bm25() returns NEGATIVE values where MORE negative means a
                    # better match. Emitting it raw inverted our fusion, because the
                    # fusion assumes higher-is-better: 0.2 * -11.09 dominated every
                    # other term and demoted Engram's best hit. Flip the sign here,
                    # at the boundary, so every consumer sees a higher-is-better score.
                    "keyword_score": -float(row["score"]),
                    "bm25_raw": float(row["score"]),
                })
            conn.close()
            # Normalise to 0..1 over the result set so our fusion weights keep their
            # meaning. A raw bm25 of 11.09 next to a cosine of 0..1 made 0.2*keyword
            # swamp every other term; the ranking order is identical, the scale is not.
            if results:
                top = max(r["keyword_score"] for r in results)
                if top > 0:
                    for r in results:
                        r["keyword_score"] = r["keyword_score"] / top
            return results
        except Exception as e:
            conn.close()
            # For a robust replica, if MATCH fails, return empty instead of crashing
            # This might happen with certain query syntax
            return []

    def __del__(self):
        # Clean up the temporary database
        if hasattr(self, 'db_path') and self.db_path.exists():
            try:
                import os
                os.remove(self.db_path)
            except:
                pass

if __name__ == "__main__":
    # Simple test
    engine = EngramEngine(Path("bench/corpus.jsonl"))
    print(f"Search for 'carbonara': {engine.search('carbonara', 5)}")
    print(f"Search for 'embedding': {engine.search('embedding', 5)}")
