import sqlite3
import os
from typing import Any, Dict, List, Optional

class EngramSource:
    """
    Read-only access to the Engram SQLite database.
    """

    def __init__(self, db_path: Optional[str] = None):
        if db_path is None:
            self.db_path = os.path.expanduser("~/.engram/engram.db")
        else:
            self.db_path = os.path.expanduser(db_path)
        
        self._conn: Optional[sqlite3.Connection] = None
        # Why the last read returned nothing. Cleared at the start of every
        # read; only set when the read itself failed (unable to open the
        # store, SQL error, row decoding). A legitimate empty result — an
        # absent id, no matching candidates — leaves it None, so callers can
        # tell "nothing found" from "the store is broken" without a raise.
        # Format: "<kind>: <detail>" where kind is engram_unavailable (the
        # store could not be opened at all) or engram_read_failed (an SQL or
        # decoding failure inside a read).
        self.last_error: Optional[str] = None

    def _fail(self, kind: str, message: str) -> None:
        """Record the cause of a failed read. Records only, never raises."""
        self.last_error = f"{kind}: {message}"

    def is_available(self) -> bool:
        """
        Checks if the database is accessible and has the expected schema.
        Must never raise.
        """
        if not os.path.exists(self.db_path):
            return False
        
        try:
            # Try to open in read-only mode
            conn = sqlite3.connect(f"file:{self.db_path}?mode=ro", uri=True)
            cursor = conn.cursor()
            # Check if 'observations' table exists
            cursor.execute("SELECT name FROM sqlite_master WHERE type='table' AND name='observations';")
            if not cursor.fetchone():
                return False
            conn.close()
            return True
        except Exception:
            return False

    def _get_connection(self) -> Optional[sqlite3.Connection]:
        """Internal helper to get a read-only connection."""
        if self._conn is not None:
            return self._conn
        
        try:
            conn = sqlite3.connect(f"file:{self.db_path}?mode=ro", uri=True)
            # Set row_factory to access columns by name
            conn.row_factory = lambda cursor, row: {
                col[0]: row[idx] for idx, col in enumerate(cursor.description)
            }
            self._conn = conn
            return self._conn
        except Exception:
            return None

    def candidates(self, query: str, top_k: int = 10) -> List[Dict[str, Any]]:
        """
        Returns a list of candidate observations matching the query.

        Terms are OR-joined: a whole-phrase LIKE almost never matches a
        natural-language query (the measured failure mode: the phrase must
        appear verbatim in title or content). Each term contributes a LIKE on
        title and content; more matching terms rank higher.

        Never raises. Returns [] both when there are no matches and when the
        read fails; the caller distinguishes the two through ``last_error``.
        """
        self.last_error = None
        conn = self._get_connection()
        if conn is None:
            self._fail("engram_unavailable", "could not open the database read-only")
            return []

        # Split on whitespace, keep alphanumeric core, drop noise words and
        # duplicates; cap the term count so a huge query cannot explode the SQL.
        stop = {"the", "a", "an", "of", "and", "or", "to", "in", "for", "on",
                "with", "is", "are", "how", "what", "de", "la", "el", "y", "en", "para"}
        terms = []
        seen = set()
        for raw in query.lower().split():
            term = "".join(ch for ch in raw if ch.isalnum())
            if not term or term in stop or term in seen or len(term) < 3:
                continue
            seen.add(term)
            terms.append(term)
        terms = terms[:8]
        if not terms:
            return []

        try:
            cursor = conn.cursor()
            # One LIKE per (term, column); every match adds 1 to the score, so
            # observations matching more terms rank first.
            matches = []
            params: list = []
            for term in terms:
                like = f"%{term}%"
                matches.append("(title LIKE ? OR content LIKE ?)")
                params.extend([like, like])
            where = " OR ".join(matches)
            score = " + ".join(
                f"(CASE WHEN title LIKE ? THEN 1 ELSE 0 END)"
                f" + (CASE WHEN content LIKE ? THEN 1 ELSE 0 END)"
                for _ in terms
            )
            score_params: list = []
            for term in terms:
                like = f"%{term}%"
                score_params.extend([like, like])
            sql = f"""
                SELECT id, title, content, ({score}) AS keyword_score
                FROM observations
                WHERE deleted_at IS NULL
                  AND ({where})
                ORDER BY keyword_score DESC, created_at DESC
                LIMIT ?
            """
            cursor.execute(sql, params + score_params + [top_k])
            rows = cursor.fetchall()
            for r in rows:
                r.setdefault("keyword_score", 0.0)
                try:
                    r["keyword_score"] = float(r["keyword_score"])
                except (TypeError, ValueError):
                    r["keyword_score"] = 0.0
            return rows
        except Exception as e:
            self._fail("engram_read_failed", f"{type(e).__name__}: {e}")
            return []

    def get(self, obs_id: int) -> Optional[Dict[str, Any]]:
        """
        Returns one observation by id, or None when absent or soft-deleted.

        Read-only and parameterised, same table and same deleted_at filter as
        candidates(); complements it with the single-row lookup find_related
        needs to resolve an observation it was given by id. Never raises.
        Returns None both for absent/soft-deleted ids and for failed reads;
        the caller distinguishes the two through ``last_error``.
        """
        self.last_error = None
        conn = self._get_connection()
        if conn is None:
            self._fail("engram_unavailable", "could not open the database read-only")
            return None
        try:
            cursor = conn.cursor()
            cursor.execute(
                "SELECT id, title, content FROM observations "
                "WHERE id = ? AND deleted_at IS NULL",
                (obs_id,),
            )
            return cursor.fetchone()
        except Exception as e:
            self._fail("engram_read_failed", f"{type(e).__name__}: {e}")
            return None

    def __del__(self):
        if self._conn:
            self._conn.close()
