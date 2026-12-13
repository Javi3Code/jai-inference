import json
import re
import sys

STOPWORDS = {
    'a', 'an', 'the', 'and', 'or', 'but', 'if', 'because', 'as', 'until', 'while', 'of', 'at', 'by', 'for', 'with', 'about', 'against', 'between', 'into', 'through', 'during', 'before', 'after', 'above', 'below', 'to', 'from', 'up', 'down', 'in', 'out', 'on', 'off', 'over', 'under', 'again', 'further', 'then', 'once', 'here', 'there', 'when', 'where', 'why', 'how', 'all', 'any', 'both', 'each', 'few', 'more', 'most', 'other', 'some', 'such', 'no', 'nor', 'not', 'only', 'own', 'same', 'so', 'than', 'too', 'very', 's', 't', 'can', 'will', 'just', 'don', 'should', 'now', 'is', 'are', 'was', 'were', 'be', 'been', 'being', 'have', 'has', 'had', 'do', 'does', 'did', 'get', 'got', 'make', 'made', 'go', 'went', 'gone', 'take', 'took', 'taken', 'say', 'said', 'tell', 'told', 'ask', 'asked', 'know', 'knew', 'known', 'think', 'thought', 'see', 'saw', 'seen', 'find', 'found', 'use', 'used', 'make', 'made', 'think', 'thought', 'get', 'got', 'set', 'set', 'put', 'put', 'how', 'what', 'which', 'who', 'whom', 'whose', 'where', 'wherefore', 'whither', 'hither', 'thither', 'it', 'its', 'they', 'them', 'their', 'theirs', 'he', 'him', 'his', 'she', 'her', 'hers', 'it', 'its', 'we', 'us', 'our', 'ours', 'you', 'your', 'yours', 'i', 'me', 'my', 'mine', 'el', 'la', 'los', 'las', 'un', 'una', 'unos', 'unas', 'y', 'e', 'o', 'u', 'de', 'del', 'en', 'con', 'por', 'para', 'a', 'que', 'si', 'no', 'su', 'sus', 'este', 'esta', 'esto', 'esa', 'ese', 'eso', 'aquello', 'aquella', 'aquello', 'como', 'cuando', 'donde', 'quien', 'cual', 'cuanto', 'muy', 'tan', 'mas', 'mucho', 'poco', 'bien', 'mal', 'siempre', 'nunca', 'jamas', 'todas', 'todo', 'todos', 'todas', 'cada', 'also', 'too', 'very', 'so', 'just', 'only', 'even', 'now', 'then', 'there', 'here', 'where', 'when', 'why', 'how', 'which', 'that', 'this', 'these', 'those', 'all', 'any', 'both', 'each', 'few', 'more', 'most', 'other', 'some', 'such', 'no', 'nor', 'not', 'only', 'own', 'same', 'so', 'than', 'too', 'very', 's', 't', 'can', 'will', 'just', 'don', 'should', 'now', 'is', 'are', 'was', 'were', 'be', 'been', 'being', 'have', 'has', 'had', 'do', 'does', 'did', 'get', 'got', 'make', 'made', 'go', 'went', 'gone', 'take', 'took', 'taken', 'say', 'said', 'tell', 'told', 'ask', 'asked', 'know', 'knew', 'known', 'think', 'thought', 'see', 'saw', 'seen', 'find', 'found', 'use', 'used', 'make', 'made', 'think', 'thought', 'get', 'got', 'set', 'set', 'put', 'put', 'how', 'what', 'which', 'who', 'whom', 'whose', 'where', 'wherefore', 'whither', 'hither', 'thither', 'it', 'its', 'they', 'them', 'their', 'theirs', 'he', 'him', 'his', 'she', 'her', 'hers', 'it', 'its', 'we', 'us', 'our', 'ours', 'you', 'your', 'yours', 'i', 'me', 'my', 'mine', 'el', 'la', 'los', 'las', 'un', 'una', 'unos', 'unas', 'y', 'e', 'o', 'u', 'de', 'del', 'en', 'con', 'por', 'para', 'a', 'que', 'si', 'no', 'su', 'sus', 'este', 'esta', 'esto', 'esa', 'ese', 'eso', 'aquello', 'aquella', 'aquello', 'como', 'cuando', 'donde', 'quien', 'cual', 'cuanto', 'muy', 'tan', 'mas', 'mucho', 'poco', 'bien', 'mal', 'siempre', 'nunca', 'jamas', 'todas', 'todo', 'todos', 'todas', 'cada'
}

def get_tokens(text):
    text = text.lower()
    # Remove non-alphanumeric and split
    tokens = re.findall(r'\w+', text)
    return {t for t in tokens if t not in STOPWORDS}

def load_corpus(path):
    corpus = {}
    with open(path, 'r') as f:
        for line in f:
            data = json.loads(line)
            # Use both title and content for target tokens
            content = data['title'] + " " + data['content']
            corpus[str(data['id'])] = get_tokens(content)
    return corpus

def load_queries(path):
    queries = []
    with open(path, 'r') as f:
        for line in f:
            queries.append(json.loads(line))
    return queries

def main():
    corpus = load_corpus('bench/corpus.jsonl')
    queries = load_queries('bench/queries.jsonl')

    class_stats = {'lexical': [], 'paraphrase': [], 'conceptual': []}
    leaks = []

    for q in queries:
        q_text = q['query']
        q_tokens = get_tokens(q_text)
        q_class = q['class']
        relevant_ids = q['relevant_ids']
        
        # Calculate shared tokens with each target
        max_shared = 0
        shared_details = []
        
        for rid in relevant_ids:
            target_tokens = corpus.get(str(rid), set())
            shared = q_tokens.intersection(target_tokens)
            count = len(shared)
            if count > max_shared:
                max_shared = count
            if count > 0:
                shared_details.append((rid, shared))
        
        class_stats[q_class].append(max_shared)
        
        if q_class == 'paraphrase' and max_shared > 0:
            leaks.append({
                'query': q_text,
                'class': q_class,
                'shared_count': max_shared,
                'shared_tokens': shared_details
            })

    print("--- Audit Results ---")
    for cls, counts in class_stats.items():
        print(f"{cls}: {len(counts)} queries, max shared tokens: {max(counts) if counts else 0}")
        # For paraphrase, we check if any are > 0
        if cls == 'paraphrase' and any(c > 0 for c in counts):
            print(f"  ERROR: Paraphrase leak detected!")

    if leaks:
        print("\n--- Leaks Detected ---")
        for leak in leaks:
            print(f"Query: '{leak['query']}' (Class: {leak['class']})")
            print(f"  Shared count: {leak['shared_count']}")
            for rid, shared in leak['shared_tokens']:
                print(f"    With target {rid}: {shared}")
        sys.exit(1)
    else:
        print("\nNo paraphrase leaks detected.")
        sys.exit(0)

if __name__ == '__main__':
    main()
