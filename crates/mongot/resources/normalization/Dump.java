import com.ibm.icu.text.Normalizer2;
import java.io.PrintWriter;
import org.apache.lucene.analysis.icu.ICUFoldingFilter;

/**
 * Writes the data of two ICU normalizers for src/analysis/normalize.rs: NFKC_Casefold (Lucene's
 * ICUNormalizer2CharFilter) and Lucene's utr30 (ICUFoldingFilter). A line is a code point, a tab and
 * the code points it becomes, or `+`, two code points and the one they compose to, or `-` and a
 * code point that has no normalization boundary before it, or `~` and one that has none after it. Hangul syllables are left out of the
 * first two: they follow the algorithm of the Unicode standard.
 *
 * <pre>
 * javac -cp icu4j.jar:lucene-analysis-icu.jar:lucene-core.jar Dump.java
 * java -cp .:icu4j.jar:lucene-analysis-icu.jar:lucene-core.jar Dump
 * </pre>
 */
public class Dump {
  public static void main(String[] args) throws Exception {
    write("nfkc_cf.txt", Normalizer2.getNFKCCasefoldInstance());
    Normalizer2 utr30 = Normalizer2.getInstance(ICUFoldingFilter.class.getResourceAsStream("utr30.nrm"), "utr30", Normalizer2.Mode.COMPOSE);
    write("utr30.txt", utr30);
  }

  static void write(String file, Normalizer2 normalizer) throws Exception {
    try (PrintWriter out = new PrintWriter(file, "UTF-8")) {
      for (int c = 0; c <= 0x10FFFF; c++) {
        boolean hangul = c >= 0xAC00 && c <= 0xD7A3;
        String mapped = normalizer.getDecomposition(c);
        if (mapped != null && !hangul) {
          out.println(hex(c) + "\t" + String.join(" ", mapped.codePoints().mapToObj(Dump::hex).toList()));
        }
        if (!normalizer.hasBoundaryBefore(c)) {
          out.println("-\t" + hex(c));
        }
        if (!normalizer.hasBoundaryAfter(c) && !hangul) {
          out.println("~\t" + hex(c));
        }
        String raw = normalizer.getRawDecomposition(c);
        if (raw != null && !hangul && raw.codePointCount(0, raw.length()) == 2) {
          int first = raw.codePointAt(0);
          int second = raw.codePointAt(Character.charCount(first));
          if (normalizer.composePair(first, second) == c) {
            out.println("+\t" + hex(first) + " " + hex(second) + " " + hex(c));
          }
        }
      }
    }
  }

  static String hex(int codePoint) {
    return Integer.toHexString(codePoint).toUpperCase();
  }
}
