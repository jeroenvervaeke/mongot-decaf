import java.io.ObjectInputStream;
import java.io.PrintWriter;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import morfologik.stemming.Dictionary;
import morfologik.stemming.DictionaryLookup;
import morfologik.stemming.WordData;
import org.apache.lucene.util.IntsRef;
import org.apache.lucene.util.fst.FST;
import org.apache.lucene.util.fst.IntsRefFSTEnum;

/**
 * Writes the words of the dictionaries of the reference build to the working directory, one file per
 * dictionary: a line for every word with the word in hexadecimal, a tab and a number. The test
 * `analysis::dictionary::tests::write_a_dictionary` turns such a file into the `.fst` in this
 * directory. Compile and run it with the Lucene and Morfologik jars on the class path.
 */
public class DumpDictionaries {
  public static void main(String[] args) throws Exception {
    // The number is the source id, by which Lucene finds the entries of the word.
    write("kuromoji", lucene(org.apache.lucene.analysis.ja.dict.TokenInfoDictionary.getInstance().getFST()));
    write("nori", lucene(org.apache.lucene.analysis.ko.dict.TokenInfoDictionary.getInstance().getFST()));
    morfologik("polish", "/morfologik/stemming/polish/polish.dict");
    morfologik("ukrainian", "/ua/net/nlp/ukrainian.dict");
    smartcn();
  }

  @SuppressWarnings("unchecked")
  static Map<String, Long> lucene(Object tokenInfo) throws Exception {
    var method = tokenInfo.getClass().getDeclaredMethod("getInternalFST");
    method.setAccessible(true);
    Map<String, Long> words = new TreeMap<>();
    IntsRefFSTEnum<Long> entries = new IntsRefFSTEnum<>((FST<Long>) method.invoke(tokenInfo));
    for (var entry = entries.next(); entry != null; entry = entries.next()) {
      IntsRef units = entry.input;
      StringBuilder word = new StringBuilder();
      for (int i = 0; i < units.length; i++) {
        word.append((char) units.ints[units.offset + i]);
      }
      words.put(hex(word.toString()), entry.output);
    }
    return words;
  }

  /**
   * The number is the line of `NAME.lemmas` with what the word becomes: its lemmas, between tabs, each as
   * the number of characters to cut at the start, the number to cut at the end and what to append.
   */
  static void morfologik(String name, String resource) throws Exception {
    Dictionary dictionary = Dictionary.read(DumpDictionaries.class.getResource(resource));
    DictionaryLookup lookup = new DictionaryLookup(dictionary);
    Map<String, Long> words = new TreeMap<>();
    Map<String, Long> lines = new LinkedHashMap<>();
    List<String> surfaces = new ArrayList<>();
    for (WordData data : new DictionaryLookup(dictionary)) {
      surfaces.add(data.getWord().toString());
    }
    for (String word : surfaces) {
      List<String> changes = new ArrayList<>();
      for (WordData data : lookup.lookup(word)) {
        changes.add(change(word, data.getStem().toString()));
      }
      if (!changes.isEmpty()) {
        words.put(hex(word), lines.computeIfAbsent(String.join("\t", changes), line -> (long) lines.size()));
      }
    }
    write(name, words);
    try (PrintWriter out = new PrintWriter(name + ".lemmas", StandardCharsets.UTF_8)) {
      lines.keySet().forEach(line -> out.print(line + "\n"));
    }
  }

  static String change(String word, String lemma) {
    int start = 0;
    int kept = 0;
    for (int from = 0; from < word.length(); from++) {
      int length = 0;
      while (from + length < word.length() && length < lemma.length() && word.charAt(from + length) == lemma.charAt(length)) {
        length++;
      }
      if (length > kept) {
        start = from;
        kept = length;
      }
    }
    return start + "," + (word.length() - start - kept) + "," + lemma.substring(kept);
  }

  /** The number is how often the word occurs, or the pair of words that has the hash. */
  static void smartcn() throws Exception {
    Class<?> dictionary = Class.forName("org.apache.lucene.analysis.cn.smart.hhmm.WordDictionary");
    Map<String, Long> words = new TreeMap<>();
    try (ObjectInputStream in = new ObjectInputStream(dictionary.getResourceAsStream("coredict.mem"))) {
      short[] slots = (short[]) in.readObject();
      char[] firsts = (char[]) in.readObject();
      char[][][] rests = (char[][][]) in.readObject();
      int[][] frequencies = (int[][]) in.readObject();
      for (int i = 0; i < firsts.length; i++) {
        for (int j = 0; firsts[i] != 0 && j < rests[slots[i]].length; j++) {
          char[] rest = rests[slots[i]][j];
          words.put(hex(firsts[i] + (rest == null ? "" : new String(rest))), (long) frequencies[slots[i]][j]);
        }
      }
    }
    write("smartcn-words", words);
    Map<String, Long> pairs = new TreeMap<>();
    try (ObjectInputStream in = new ObjectInputStream(dictionary.getResourceAsStream("bigramdict.mem"))) {
      long[] hashes = (long[]) in.readObject();
      int[] frequencies = (int[]) in.readObject();
      for (int i = 0; i < hashes.length; i++) {
        if (hashes[i] != 0) {
          pairs.put(HexFormat.of().formatHex(ByteBuffer.allocate(8).putLong(hashes[i]).array()), (long) frequencies[i]);
        }
      }
    }
    write("smartcn-pairs", pairs);
  }

  static String hex(String word) {
    return HexFormat.of().formatHex(word.getBytes(StandardCharsets.UTF_8));
  }

  static void write(String name, Map<String, Long> words) throws Exception {
    try (PrintWriter out = new PrintWriter(name + ".words", StandardCharsets.UTF_8)) {
      words.forEach((word, number) -> out.print(word + "\t" + number + "\n"));
    }
  }
}
