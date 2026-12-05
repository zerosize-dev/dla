using System;

namespace DlaDotnetTools
{
    /// <summary>Immediate dominators of a graph in compressed rows form (Cooper, Harvey, Kennedy).</summary>
    public static class Dominators
    {
        /// <summary>Node ids are 0..n-1. <paramref name="start"/> has n+1 entries and the successors of
        /// node i are <c>targets[start[i] .. start[i+1])</c>. The result has the immediate dominator of
        /// each node (-1 for the root and for nodes the root does not reach). <paramref name="order"/>
        /// receives the reached nodes in reverse post order (root first).</summary>
        public static int[] Compute(int n, int[] start, int[] targets, int root, out int[] order)
        {
            // Depth-first numbering without recursion.
            var post = new int[n];
            var number = new int[n];
            Array.Fill(number, -1);
            var cursor = new int[n];
            var stack = new int[n];
            int sp = 0, counter = 0;
            stack[sp++] = root;
            number[root] = -2; // seen
            cursor[root] = start[root];
            while (sp > 0)
            {
                int v = stack[sp - 1];
                if (cursor[v] < start[v + 1])
                {
                    int w = targets[cursor[v]++];
                    if (number[w] == -1)
                    {
                        number[w] = -2;
                        cursor[w] = start[w];
                        stack[sp++] = w;
                    }
                }
                else
                {
                    post[counter] = v;
                    number[v] = counter++;
                    sp--;
                }
            }
            int reached = counter;
            order = new int[reached];
            for (int i = 0; i < reached; i++)
            {
                order[i] = post[reached - 1 - i];
            }

            // Predecessors, only among reached nodes.
            var predStart = new int[n + 1];
            for (int i = 0; i < reached; i++)
            {
                int v = order[i];
                for (int e = start[v]; e < start[v + 1]; e++)
                {
                    predStart[targets[e] + 1]++;
                }
            }
            for (int i = 0; i < n; i++)
            {
                predStart[i + 1] += predStart[i];
            }
            var preds = new int[predStart[n]];
            var fill = new int[n];
            for (int i = 0; i < reached; i++)
            {
                int v = order[i];
                for (int e = start[v]; e < start[v + 1]; e++)
                {
                    int w = targets[e];
                    preds[predStart[w] + fill[w]++] = v;
                }
            }

            var idom = new int[n];
            Array.Fill(idom, -1);
            idom[root] = root;
            bool changed = true;
            while (changed)
            {
                changed = false;
                for (int i = 1; i < reached; i++)
                {
                    int b = order[i];
                    int nd = -1;
                    for (int e = predStart[b]; e < predStart[b + 1]; e++)
                    {
                        int p = preds[e];
                        if (idom[p] == -1)
                        {
                            continue;
                        }
                        nd = nd == -1 ? p : Intersect(p, nd, idom, number);
                    }
                    if (nd != idom[b])
                    {
                        idom[b] = nd;
                        changed = true;
                    }
                }
            }
            idom[root] = -1;
            return idom;
        }

        private static int Intersect(int a, int b, int[] idom, int[] number)
        {
            while (a != b)
            {
                while (number[a] < number[b])
                {
                    a = idom[a];
                }
                while (number[b] < number[a])
                {
                    b = idom[b];
                }
            }
            return a;
        }
    }
}
