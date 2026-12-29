import java.io.DataOutputStream;
import java.io.FileOutputStream;
import java.lang.reflect.Field;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;

/**
 * Writes the tables of a scanner that JFlex generated, for src/analysis/scanner.rs: for each table
 * a count (u32), the width of a value in bytes (u8: 2 or 4) and the values, all little-endian.
 *
 * <pre>
 * javac -cp lucene-core.jar:lucene-analysis-common.jar Dump.java
 * java -cp .:lucene-core.jar Dump org.apache.lucene.analysis.standard.StandardTokenizerImpl standard.tables
 * java -cp .:lucene-analysis-common.jar Dump org.apache.lucene.analysis.email.UAX29URLEmailTokenizerImpl url_email.tables
 * </pre>
 */
public class Dump {
  public static void main(String[] args) throws Exception {
    Class<?> scanner = Class.forName(args[0]);
    String[] tables = {"ZZ_LEXSTATE", "ZZ_CMAP_TOP", "ZZ_CMAP_BLOCKS", "ZZ_ACTION", "ZZ_ROWMAP", "ZZ_TRANS", "ZZ_ATTRIBUTE"};
    try (DataOutputStream out = new DataOutputStream(new FileOutputStream(args[1]))) {
      for (String name : tables) {
        Field field = scanner.getDeclaredField(name);
        field.setAccessible(true);
        int[] values = (int[]) field.get(null);
        boolean wide = false;
        for (int value : values) {
          wide |= value != (short) value;
        }
        ByteBuffer bytes = ByteBuffer.allocate(5 + values.length * (wide ? 4 : 2)).order(ByteOrder.LITTLE_ENDIAN);
        bytes.putInt(values.length).put((byte) (wide ? 4 : 2));
        for (int value : values) {
          if (wide) {
            bytes.putInt(value);
          } else {
            bytes.putShort((short) value);
          }
        }
        out.write(bytes.array());
      }
    }
  }
}
