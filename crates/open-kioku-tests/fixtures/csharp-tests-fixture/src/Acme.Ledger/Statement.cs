namespace Acme.Ledger;

/// <summary>Closes a period by posting its total.</summary>
public sealed class Statement
{
    private readonly Posting posting = new Posting();

    public decimal Close(decimal total)
    {
        posting.Post(total, credit: true);
        return posting.Balance;
    }
}
